//! Where the session ticket is kept between the runs of a session.

use std::{fmt::Write as _, future::Future, io, pin::Pin};

use rig_memory::AsyncStore;

/// A future a [`TicketStore`] returns.
pub type TicketFuture<'a, T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>;

/// Keeps the session ticket of each session, so the next run of the session, on any replica
/// sharing the store, starts from it.
pub trait TicketStore: Send + Sync + 'static {
    /// The ticket stored for `session_id`; `None` when there is none yet.
    fn load_ticket<'a>(&'a self, session_id: &'a str) -> TicketFuture<'a, Option<String>>;

    /// Store `ticket` for `session_id`, replacing the one stored.
    fn save_ticket<'a>(&'a self, session_id: &'a str, ticket: &'a str) -> TicketFuture<'a, ()>;
}

/// Tickets kept in a Rig memory store, the one the agent keeps its conversations in, as a file per
/// session under `triplecloud/tickets/`.
#[derive(Debug, Clone)]
pub struct MemoryTickets<S> {
    store: S,
}

impl<S> MemoryTickets<S> {
    /// Tickets kept in `store`.
    pub const fn new(store: S) -> Self {
        Self { store }
    }

    /// The file of `session_id`: its bytes in hexadecimal, so any id is one valid file name.
    fn file_of(session_id: &str) -> String {
        let mut file = String::from("triplecloud/tickets/");
        for byte in session_id.bytes() {
            // Writing to a `String` cannot fail.
            let _ = write!(file, "{byte:02x}");
        }
        file
    }
}

impl<S> TicketStore for MemoryTickets<S>
where
    S: AsyncStore + Send + Sync + 'static,
{
    fn load_ticket<'a>(&'a self, session_id: &'a str) -> TicketFuture<'a, Option<String>> {
        Box::pin(async move {
            match self.store.read_file_async(&Self::file_of(session_id)).await {
                Ok(bytes) => String::from_utf8(bytes)
                    .map(Some)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        })
    }

    fn save_ticket<'a>(&'a self, session_id: &'a str, ticket: &'a str) -> TicketFuture<'a, ()> {
        Box::pin(async move {
            self.store
                .write_file_async(&Self::file_of(session_id), ticket.as_bytes())
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use rig_memory::MemoryStore;

    use super::*;

    #[tokio::test]
    async fn a_ticket_is_kept_per_session_in_the_memory_store() {
        let tickets = MemoryTickets::new(MemoryStore::default());

        assert_eq!(tickets.load_ticket("a/../b").await.unwrap(), None);
        tickets.save_ticket("a/../b", "ticket-1").await.unwrap();
        tickets.save_ticket("other", "ticket-2").await.unwrap();
        tickets.save_ticket("a/../b", "ticket-3").await.unwrap();

        assert_eq!(
            tickets.load_ticket("a/../b").await.unwrap().as_deref(),
            Some("ticket-3")
        );
        assert_eq!(
            tickets.load_ticket("other").await.unwrap().as_deref(),
            Some("ticket-2")
        );
    }
}
