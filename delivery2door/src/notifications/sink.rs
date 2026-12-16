use crate::notifications::notifier::DeliveryEvent;
use crate::notifications::template::NotificationValues;

use std::fmt;
use std::future::Future;
use std::pin::Pin;

/// Why a notification could not be delivered.
#[derive(Debug)]
pub enum SinkError {
    /// The message could not be built from the templates or the configured addresses.
    Message(String),
    /// The sink could not be reached, or refused the message.
    Send(String),
}

impl fmt::Display for SinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SinkError::Message(msg) => write!(f, "message could not be built: {}", msg),
            SinkError::Send(msg) => write!(f, "sending failed: {}", msg),
        }
    }
}

/// The future returned by [`NotificationSink::send`]. Boxed by hand for the same reason as in
/// `sources::source`: the sinks live in a `Vec<Box<dyn NotificationSink>>`, so the trait has to stay
/// object-safe.
pub type SendFuture<'a> = Pin<Box<dyn Future<Output = Result<(), SinkError>> + Send + 'a>>;

/// One notification of a poll cycle: what happened, and the values its templates are filled with.
pub struct Notification {
    pub event: DeliveryEvent,
    pub values: NotificationValues,
}

/// Where a message stands among the messages about the same delivery, so a mail client can show them
/// as one thread.
pub struct MessageThread {
    /// The message id of this message, with its angle brackets.
    pub messageId: String,
    /// The first message about the delivery, which this one replies to. `None` for the first one.
    pub replyTo: Option<String>,
}

/// Somewhere a notification can be delivered to - a mail account today, more later.
pub trait NotificationSink: Send + Sync {
    /// Identifies the sink in the log.
    fn name(&self) -> &str;

    /// Delivers the notifications of one poll cycle as a single message, in the order given, followed
    /// by `footer` - plain text about the state of the door, not from a template - and as part of
    /// `thread`. Never called with an empty slice. Failing must not stop anything else: the caller
    /// only logs it.
    ///
    /// The event picks the text: a sink may word an expected delivery differently from a done one.
    fn send(&self, notifications: &[Notification], footer: &str, thread: &MessageThread) -> SendFuture<'_>;
}
