//! The kill stream: the connection a runtime keeps open to the delivery service, and the order in
//! which it applies a frame's rules.
//!
//! A runtime must detect a silent stream. A connection that a proxy, a NAT or a failover dropped
//! without closing stays open on the client and delivers nothing: no kill arrives until the next
//! poll, and that poll moves the kill cursor past the kills it brought, so their severities are
//! lost. The service sends a heartbeat comment on an idle stream, so a connection silent for the
//! idle timeout is taken for lost and replaced.

use std::sync::Arc;

use reqwest::{StatusCode, header};
use tokio::time::timeout;

use super::{
    BundleOrigin, KILL_STREAM_MAX_RECONNECT_DELAY, KillStep, Shared, jittered,
    sse::{SseFrame, SseFrameDecoder},
    state::ReceivedKill,
};

/// How one connection of the kill stream ended.
enum StreamEnd {
    /// The service answered `200` and the stream later ended, failed or fell silent.
    WasOpen,
    /// The service could not be reached, or answered otherwise.
    NeverOpened,
}

impl Shared {
    /// Follow the kill stream until the task is aborted. After a connection that opened, the next
    /// one waits the configured reconnect delay; after each one that did not, the wait doubles,
    /// up to [`KILL_STREAM_MAX_RECONNECT_DELAY`]. Every wait is jittered.
    pub(super) async fn follow_kill_stream(self: Arc<Self>) {
        let first_delay = self.options.kill_stream_reconnect_delay;
        let longest_delay = KILL_STREAM_MAX_RECONNECT_DELAY.max(first_delay);
        let mut delay = first_delay;
        loop {
            let end = self.read_kill_stream().await;
            self.status
                .send_modify(|status| status.is_kill_stream_open = false);
            if matches!(end, StreamEnd::WasOpen) {
                delay = first_delay;
            }
            tokio::time::sleep(jittered(delay)).await;
            if matches!(end, StreamEnd::NeverOpened) {
                delay = delay.saturating_mul(2).min(longest_delay);
            }
        }
    }

    /// Open one connection of the kill stream with `Last-Event-ID` = the kill cursor (none when it
    /// is `None`), and apply its frames until it ends, fails or falls silent. No request timeout:
    /// the stream stays open for as long as it keeps sending.
    async fn read_kill_stream(&self) -> StreamEnd {
        let cursor = self.lock_state().kill_cursor();
        let path = format!("/sdk/v1/environments/{}/kills", self.options.environment);
        let mut request = self
            .http
            .get(self.url(&path))
            .bearer_auth(&self.options.sdk_key)
            .header(header::ACCEPT, "text/event-stream");
        if let Some(cursor) = cursor {
            request = request.header("last-event-id", cursor.to_string());
        }
        let idle_timeout = self.options.kill_stream_idle_timeout;
        // Bounded too: a connection can fall silent before the response head as well as after it.
        let Ok(Ok(mut response)) = timeout(idle_timeout, request.send()).await else {
            return StreamEnd::NeverOpened;
        };
        if response.status() != StatusCode::OK {
            return StreamEnd::NeverOpened;
        }
        self.status
            .send_modify(|status| status.is_kill_stream_open = true);
        let mut decoder = SseFrameDecoder::default();
        // Dropping the response on a silent connection closes it, whether or not the peer is there.
        while let Ok(Ok(Some(chunk))) = timeout(idle_timeout, response.chunk()).await {
            for frame in decoder.push(&chunk) {
                self.handle_kill_frame(&frame).await;
            }
        }
        StreamEnd::WasOpen
    }

    /// Apply one frame by the kill frame rules. A swap is written to the state directory; a
    /// resync, an unreadable frame and a refused kill make the runtime poll.
    async fn handle_kill_frame(&self, frame: &SseFrame) -> KillStep {
        let step = if frame.is_comment {
            KillStep::Heartbeat
        } else {
            match frame.event.as_deref() {
                Some("kill") => self.take_kill_frame(frame).await,
                Some("resync") => KillStep::Resync,
                _ => KillStep::Unreadable,
            }
        };
        match &step {
            KillStep::Applied {
                has_swapped: true, ..
            } => self.persist().await,
            KillStep::Resync | KillStep::Unreadable | KillStep::Refused { .. } => {
                self.poll().await;
            }
            KillStep::Heartbeat | KillStep::Ignored { .. } | KillStep::Applied { .. } => {}
        }
        if !matches!(step, KillStep::Heartbeat) {
            let recorded = step.clone();
            self.status
                .send_modify(|status| status.last_kill = Some(recorded));
        }
        step
    }

    /// Apply a `kill` frame: read it, then the cursor rule, then acceptance, so a kill already
    /// brought is ignored without judging its bundle.
    async fn take_kill_frame(&self, frame: &SseFrame) -> KillStep {
        let Some((kill, envelope)) = ReceivedKill::from_frame(frame) else {
            return KillStep::Unreadable;
        };
        let ignored = self.lock_state().ignored_kill(kill.serial);
        if let Some(ignored) = ignored {
            return ignored;
        }
        let serial = kill.serial;
        match self.accept_bundle(&envelope, BundleOrigin::Kill).await {
            Ok(accepted) => {
                let now = self.options.now();
                self.change_state(|state| state.take_kill(kill, accepted, now))
            }
            Err(refusal) => KillStep::Refused { serial, refusal },
        }
    }
}
