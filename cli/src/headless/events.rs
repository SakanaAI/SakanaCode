//! The run's events, and how long a stopped run waits for them.

use std::future::Future;

use sakanacode_core::protocol::Event;
use sakanacode_core::session::client::Conversation;
use tokio::sync::watch;
use tokio::task::yield_now;

/// The events of a run's conversation.
///
/// After a stop signal they end once the session has shut down and the events
/// that it had emitted by then have been read.
pub struct Events<'a> {
    convo: &'a mut Conversation,
    stop: watch::Receiver<bool>,
}

impl<'a> Events<'a> {
    /// Create the reader of the events of `convo`. `stop` holds whether a stop
    /// signal has arrived.
    pub fn new(convo: &'a mut Conversation, stop: watch::Receiver<bool>) -> Self {
        Self { convo, stop }
    }

    /// Wait for the next event.
    ///
    /// After a stop signal, if no event is there yet, this ends the session and
    /// waits until it has shut down.
    ///
    /// # Returns
    ///
    /// The event, or `None` once there are no more.
    pub async fn next(&mut self) -> Option<Event> {
        tokio::select! {
            biased;
            event = self.convo.next_event() => return event,
            Ok(_) = self.stop.wait_for(|&stopped| stopped) => {}
        }
        // How long an interrupted turn may take is the session's decision, so
        // this wait has no limit of its own. The costs are that a slow
        // `turn.cancel` hook is cut off when the session's limit runs out, that
        // what the turn emits during the wait is reported only afterwards, and
        // that the run hangs if the session never shuts down.
        self.convo.shutdown().await;
        // The turn is gone, so everything it emitted is in the queue. Waiting
        // for the events to end could take longer: a module that is still
        // starting up keeps them open.
        queued(self.convo.next_event()).await
    }
}

/// Take the event that `next` has ready, without waiting for one to arrive.
async fn queued<T>(next: impl Future<Output = Option<T>>) -> Option<T> {
    tokio::select! {
        biased;
        event = next => event,
        // One poll is not enough: after many events in a row, tokio holds back
        // the next one, even if it is there, until the task has yielded.
        () = yield_now() => None,
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::time::Duration;

    use tokio::sync::mpsc;
    use tokio::time::timeout;

    use super::*;

    /// Far longer than any wait below needs, so that a busy machine cannot
    /// fail a test.
    const GENEROUS: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn queued_events_are_all_taken() {
        let (queue, mut events) = mpsc::unbounded_channel();
        // More than tokio lets a task receive before it has to yield.
        let sent = 0..1000;
        for event in sent.clone() {
            queue.send(event).unwrap();
        }

        for event in sent {
            assert_eq!(queued(events.recv()).await, Some(event));
        }
        assert_eq!(timeout(GENEROUS, queued(events.recv())).await, Ok(None));
    }

    #[tokio::test]
    async fn an_event_that_has_not_arrived_is_not_awaited() {
        let next = queued(pending::<Option<()>>());

        assert_eq!(timeout(GENEROUS, next).await, Ok(None));
    }
}
