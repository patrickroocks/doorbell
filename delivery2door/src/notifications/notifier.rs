use crate::configStore::ConfigStore;
use crate::crawlers::deliveryWindow::DeliveryWindow;
use crate::logger::eventTypes::{LogEvent, LogEventType};
use crate::notifications::createSink;
use crate::notifications::sink::{MessageThread, Notification, NotificationSink};
use crate::notifications::template::{NotificationValues, validate};

use chrono::{DateTime, Local};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{error, info};
use uuid::Uuid;

/// The right side of the message ids: unique per message thanks to the uuid on the left, so it only
/// has to look like a domain.
const MESSAGE_ID_DOMAIN: &str = "delivery2door.local";

/// Date format of `{deliveryDate}`, the same the doorbell uses for a rule's dates.
const DATE_FORMAT: &str = "%Y-%m-%d";
/// Date format of `{itemDate}`: when the mail was sent, to the minute, so it can be found in the folder.
const ITEM_DATE_FORMAT: &str = "%Y-%m-%d %H:%M";

/// What happened to a delivery, i.e. what the notification is about.
///
/// Every event is about the delivery's rule, so the shared prefix is intended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum DeliveryEvent {
    /// A delivery was announced for the first time and got its rule.
    RuleCreated,
    /// A later announcement moved the window of an existing rule.
    RuleMoved,
    /// The package was delivered, so its rule was deleted.
    RuleDeleted,
}

impl DeliveryEvent {
    /// The word a template puts into its sentence, so one template reads correctly for both cases.
    fn asWord(&self) -> &'static str {
        match self {
            DeliveryEvent::RuleCreated => "created",
            DeliveryEvent::RuleMoved => "moved",
            DeliveryEvent::RuleDeleted => "deleted",
        }
    }
}

/// The item that caused a notification - the mail that announced the delivery, moved it or reported
/// it delivered - so the reader can look it up.
#[derive(Clone, Copy)]
pub struct FoundIn<'a> {
    pub sourceName: &'a str,
    pub itemTitle: &'a str,
    pub itemSender: &'a str,
    pub itemSentAt: DateTime<Local>,
}

/// Everything a notification can talk about.
pub struct DeliveryNotification<'a> {
    pub event: DeliveryEvent,
    /// Which carrier, from the crawler that found the announcement.
    pub carrier: &'a str,
    /// The delivery id, with the package number if the order has several: "302-1111111-1111111 (2)".
    pub trackingNumber: &'a str,
    /// The delivery id alone, whose packages the status table of the message lists.
    pub deliveryId: &'a str,
    pub foundIn: FoundIn<'a>,
    pub ruleId: i64,
    pub ruleName: &'a str,
    pub window: &'a DeliveryWindow,
    /// Only set for `RuleMoved`.
    pub previousWindow: Option<&'a DeliveryWindow>,
    /// How many other rules of the same delivery id are still active - only for a delivery split
    /// into packages (an Amazon order), `None` for one that is a single package anyway.
    pub remainingRules: Option<usize>,
    /// Only for `RuleDeleted` of an order split into packages: how many of them have arrived.
    pub packages: Option<PackageProgress>,
}

/// How far an order split into packages is delivered.
#[derive(Clone, Copy)]
pub struct PackageProgress {
    pub delivered: usize,
    /// Every package of the order that is or was on its way - delivered, announced or late.
    pub total: usize,
}

impl PackageProgress {
    pub fn isComplete(&self) -> bool {
        self.delivered >= self.total
    }
}

/*
Notifier implementation
-----------------------

Tells every configured sink when a delivery got a rule, its rule was moved or deleted.

`notify` only collects; `flush` sends what was collected as one message per sink. The poll service
flushes at the end of every cycle, so a mail about an order with six packages, or a cycle that reads
several mails, becomes one message instead of one per rule.

Deliberately fire-and-forget from the caller's point of view: a sink that is unreachable must never
keep a door rule from being created, so a failure is logged and nothing else. The service log is what
tells whether the mails really went out.
*/
pub struct Notifier {
    sinks: Vec<Box<dyn NotificationSink>>,
    logTx: mpsc::Sender<LogEvent>,
    /// Collected since the last `flush`, in the order they happened.
    pending: Mutex<Vec<PendingNotification>>,
}

/// A collected notification, with what the service log says about it once it was sent.
struct PendingNotification {
    notification: Notification,
    logText: String,
    delivery: DeliveryRef,
}

/// A delivery that a message talks about: its rule name prefix (the carrier) and its delivery id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryRef {
    pub carrier: String,
    pub deliveryId: String,
}

impl Notifier {
    /// Builds all sinks and checks their templates. A bad template or an unusable SMTP setup is a
    /// config error, so it stops the service here instead of failing at the first delivery.
    pub fn new(cfg: &ConfigStore, logTx: mpsc::Sender<LogEvent>) -> Self {
        let mut sinks: Vec<Box<dyn NotificationSink>> = Vec::new();
        for sinkCfg in &cfg.notificationSinks {
            for template in sinkCfg.templates() {
                if let Err(e) = validate(template) {
                    ConfigStore::handleError(&format!("Invalid template of notification sink \"{}\"", sinkCfg.name()), e);
                }
            }
            match createSink(sinkCfg) {
                Ok(sink) => sinks.push(sink),
                Err(e) => ConfigStore::handleError(&format!("Invalid notification sink \"{}\"", sinkCfg.name()), e),
            }
        }

        if sinks.is_empty() {
            info!("No notification sinks configured, deliveries are only written to the service log");
        } else {
            info!(
                "Notification sink(s): {}",
                sinks.iter().map(|sink| sink.name()).collect::<Vec<_>>().join(", ")
            );
        }
        Notifier {
            sinks,
            logTx,
            pending: Mutex::new(Vec::new()),
        }
    }

    /// A notifier that sends nothing, for tests of the code that notifies.
    #[cfg(test)]
    pub fn withoutSinks(logTx: mpsc::Sender<LogEvent>) -> Self {
        Notifier {
            sinks: Vec::new(),
            logTx,
            pending: Mutex::new(Vec::new()),
        }
    }

    /// Collects one notification; it goes out with the next `flush`.
    pub fn notify(&self, notification: &DeliveryNotification<'_>) {
        if self.sinks.is_empty() {
            return;
        }
        let pending = PendingNotification {
            notification: Notification {
                event: notification.event,
                values: valuesOf(notification),
            },
            logText: format!("delivery {} ({})", notification.trackingNumber, notification.window),
            delivery: DeliveryRef {
                carrier: notification.carrier.to_string(),
                deliveryId: notification.deliveryId.to_string(),
            },
        };
        self.pending.lock().unwrap().push(pending);
    }

    /// Sends everything collected since the last call as one message to every sink, with a footer at
    /// its end. `footerFor` writes it, from the deliveries the message talks about - each once, in
    /// the order they first appear. Nothing is sent if nothing was collected. Errors are logged, never
    /// propagated; what could not be sent is dropped, as a retry would repeat it in the next message
    /// that does go out.
    ///
    /// The message replies to the first message about its first delivery, see `threadFor`. Once a
    /// sink took it, it starts the thread of every delivery it talks about that has none yet - not
    /// before, or the next message would reply to one that never arrived.
    pub async fn flush(&self, threads: &dyn ThreadStore, footerFor: impl FnOnce(&[DeliveryRef]) -> String) {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        if pending.is_empty() {
            return;
        }
        let logText = pending.iter().map(|p| p.logText.as_str()).collect::<Vec<_>>().join(", ");
        let mut deliveries: Vec<DeliveryRef> = Vec::new();
        for p in &pending {
            if !deliveries.contains(&p.delivery) {
                deliveries.push(p.delivery.clone());
            }
        }
        let footer = footerFor(&deliveries);
        let footer = footer.as_str();
        let notifications: Vec<Notification> = pending.into_iter().map(|p| p.notification).collect();
        let thread = threadFor(&deliveries, threads);

        let mut sent = false;
        for sink in &self.sinks {
            match sink.send(&notifications, footer, &thread).await {
                Ok(()) => {
                    sent = true;
                    info!("Sink {}: sent {} notification(s): {}", sink.name(), notifications.len(), logText);
                    self.logEvent(LogEventType::NotificationSent, format!("Sink {}: {}", sink.name(), logText)).await;
                }
                Err(e) => {
                    // The rules were created either way - the notification is the only thing lost.
                    error!(
                        "Sink {}: could not send {} notification(s) ({}): {}",
                        sink.name(),
                        notifications.len(),
                        logText,
                        e
                    );
                    self.logEvent(
                        LogEventType::NotificationFailed,
                        format!("Sink {}: {} failed: {}", sink.name(), logText, e),
                    )
                    .await;
                }
            }
        }
        if sent {
            for delivery in &deliveries {
                threads.startThread(&delivery.deliveryId, &thread.messageId);
            }
        }
    }

    async fn logEvent(&self, eventType: LogEventType, details: String) {
        self.logTx.send(LogEvent::new(eventType, details)).await.unwrap_or_default();
    }
}

/// The values of a notification's placeholders. The same for every event, so a template for a
/// deleted rule can use everything a template for a created one can.
fn valuesOf(notification: &DeliveryNotification<'_>) -> NotificationValues {
    // The note is empty for a new rule, so a single template reads correctly either way - a
    // template cannot say "only if there was a previous window".
    let previousWindowNote = match notification.previousWindow {
        Some(window) => format!(" (previously {})", window),
        None => String::new(),
    };
    // A template cannot choose between two sentences either, so the choice is made here. Only a
    // delivered package of an order knows how far the order is.
    let partial = notification.packages.is_some_and(|p| !p.isComplete());
    let deliveryStatus = match notification.packages {
        Some(p) if p.isComplete() => "This delivery is completed".to_string(),
        Some(p) => format!("{} of {} packages received for this delivery", p.delivered, p.total),
        None => String::new(),
    };
    NotificationValues::new()
        .set("event", notification.event.asWord())
        .set("previousWindowNote", previousWindowNote)
        .set("carrier", notification.carrier)
        .set("trackingNumber", notification.trackingNumber)
        .set("deliveryDate", notification.window.from.format(DATE_FORMAT).to_string())
        .set("deliveryWindow", notification.window.to_string())
        .set(
            "previousWindow",
            notification.previousWindow.map(|window| window.to_string()).unwrap_or_default(),
        )
        .set("ruleId", notification.ruleId.to_string())
        .set("ruleName", notification.ruleName)
        .set("source", notification.foundIn.sourceName)
        .set("itemTitle", notification.foundIn.itemTitle)
        .set("itemSender", notification.foundIn.itemSender)
        .set("itemDate", notification.foundIn.itemSentAt.format(ITEM_DATE_FORMAT).to_string())
        // With its trailing space, so "has been {partialFlag}completed" reads right either way.
        .set("partialFlag", if partial { "partially " } else { "" })
        .set("deliveryStatus", deliveryStatus)
        .set(
            "packagesDelivered",
            notification.packages.map(|p| p.delivered.to_string()).unwrap_or_default(),
        )
        .set(
            "packagesTotal",
            notification.packages.map(|p| p.total.to_string()).unwrap_or_default(),
        )
        .set(
            "remainingRulesCount",
            // A delivery that is not split into packages has no other rules.
            notification.remainingRules.unwrap_or(0).to_string(),
        )
}

/// Remembers which message started the thread of a delivery - `AnnouncementStore`, so the thread
/// survives a restart.
pub trait ThreadStore: Sync {
    fn threadOf(&self, deliveryId: &str) -> Option<String>;
    /// Keeps the thread a delivery already has.
    fn startThread(&self, deliveryId: &str, messageId: &str);
}

/// The thread of a message about `deliveries`: it replies to the first message about the first of
/// them - the one its subject names. A message about several orders joins one thread only.
fn threadFor(deliveries: &[DeliveryRef], threads: &dyn ThreadStore) -> MessageThread {
    MessageThread {
        messageId: format!("<{}@{}>", Uuid::new_v4(), MESSAGE_ID_DOMAIN),
        replyTo: deliveries.first().and_then(|first| threads.threadOf(&first.deliveryId)),
    }
}

/// Handed to the reconciler, which does not need to know how many sinks there are.
pub type SharedNotifier = Arc<Notifier>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::sink::{SendFuture, SinkError};
    use crate::notifications::template::render;
    use chrono::TimeZone;
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeThreads(Mutex<HashMap<String, String>>);

    impl ThreadStore for FakeThreads {
        fn threadOf(&self, deliveryId: &str) -> Option<String> {
            self.0.lock().unwrap().get(deliveryId).cloned()
        }
        fn startThread(&self, deliveryId: &str, messageId: &str) {
            self.0.lock().unwrap().entry(deliveryId.to_string()).or_insert(messageId.to_string());
        }
    }

    /// Message id and the id it replies to, of every message a sink took.
    type SentThreads = Arc<Mutex<Vec<(String, Option<String>)>>>;

    /// Writes down the thread of every message it is given, and takes them - or refuses them all.
    struct RecordingSink {
        sent: SentThreads,
        fails: Arc<Mutex<bool>>,
    }

    impl NotificationSink for RecordingSink {
        fn name(&self) -> &str {
            "recording"
        }
        fn send(&self, _: &[Notification], _: &str, thread: &MessageThread) -> SendFuture<'_> {
            let result = if *self.fails.lock().unwrap() {
                Err(SinkError::Send("unreachable".to_string()))
            } else {
                self.sent.lock().unwrap().push((thread.messageId.clone(), thread.replyTo.clone()));
                Ok(())
            };
            Box::pin(async move { result })
        }
    }

    fn sentAt() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 12, 9, 17, 26, 0).unwrap()
    }

    fn window() -> DeliveryWindow {
        DeliveryWindow {
            from: Local.with_ymd_and_hms(2026, 12, 9, 8, 0, 0).unwrap(),
            to: Local.with_ymd_and_hms(2026, 12, 9, 20, 0, 0).unwrap(),
        }
    }

    fn notifyAbout(notifier: &Notifier, deliveryId: &str) {
        let window = window();
        notifier.notify(&DeliveryNotification {
            event: DeliveryEvent::RuleCreated,
            carrier: "Amazon",
            trackingNumber: deliveryId,
            deliveryId,
            foundIn: FoundIn {
                sourceName: "mail",
                itemTitle: "Versendet",
                itemSender: "amazon",
                itemSentAt: sentAt(),
            },
            ruleId: 1,
            ruleName: deliveryId,
            window: &window,
            previousWindow: None,
            remainingRules: None,
            packages: None,
        });
    }

    #[tokio::test]
    async fn theMessagesAboutADeliveryReplyToTheFirstThatArrived() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let fails = Arc::new(Mutex::new(true));
        let (logTx, _logRx) = mpsc::channel(16);
        let notifier = Notifier {
            sinks: vec![Box::new(RecordingSink {
                sent: sent.clone(),
                fails: fails.clone(),
            })],
            logTx,
            pending: Mutex::new(Vec::new()),
        };
        let threads = FakeThreads::default();

        // A message that did not go out starts no thread.
        notifyAbout(&notifier, "302-A");
        notifier.flush(&threads, |_| String::new()).await;
        assert_eq!(threads.threadOf("302-A"), None);

        // The first message that arrives starts the thread of every order it talks about.
        *fails.lock().unwrap() = false;
        notifyAbout(&notifier, "302-A");
        notifyAbout(&notifier, "302-B");
        notifier.flush(&threads, |_| String::new()).await;
        let (first, replyTo) = sent.lock().unwrap()[0].clone();
        assert_eq!(replyTo, None);
        assert!(first.starts_with('<') && first.ends_with("@delivery2door.local>"), "{}", first);
        assert_eq!(threads.threadOf("302-A").as_ref(), Some(&first));
        assert_eq!(threads.threadOf("302-B").as_ref(), Some(&first));

        // Later ones reply to it, with an id of their own; a new order joins the thread of the first.
        notifyAbout(&notifier, "302-B");
        notifyAbout(&notifier, "302-C");
        notifier.flush(&threads, |_| String::new()).await;
        let (second, replyTo) = sent.lock().unwrap()[1].clone();
        assert_ne!(second, first);
        assert_eq!(replyTo.as_ref(), Some(&first));
        assert_eq!(threads.threadOf("302-B").as_ref(), Some(&first));
        assert_eq!(threads.threadOf("302-C").as_ref(), Some(&second));
    }

    #[test]
    fn theTemplatesOfTheExampleConfigNeedOneLine() {
        let earlier = window();
        let later = DeliveryWindow {
            from: Local.with_ymd_and_hms(2026, 12, 9, 15, 15, 0).unwrap(),
            to: Local.with_ymd_and_hms(2026, 12, 9, 21, 0, 0).unwrap(),
        };
        let mut notification = DeliveryNotification {
            event: DeliveryEvent::RuleMoved,
            carrier: "Amazon",
            trackingNumber: "305-6949061-6502718 (2)",
            deliveryId: "305-6949061-6502718",
            foundIn: FoundIn {
                sourceName: "mail",
                itemTitle: "In Zustellung",
                itemSender: "amazon",
                itemSentAt: sentAt(),
            },
            ruleId: 7,
            ruleName: "Amazon 305-6949061-6502718 (2)",
            window: &later,
            previousWindow: Some(&earlier),
            remainingRules: Some(3),
            packages: None,
        };
        let example: serde_json::Value = serde_json::from_str(include_str!("../../config/config-release.json.example")).unwrap();
        let sink = &example["notificationSinks"][0];
        let expected = sink["bodyDeliveryExpected"].as_str().unwrap();
        let done = sink["bodyDeliveryDone"].as_str().unwrap();

        assert_eq!(
            render(expected, &valuesOf(&notification)).unwrap(),
            "Amazon 305-6949061-6502718 (2): door rule moved, 2026-12-09 15:15 - 2026-12-09 21:00 \
             (previously 2026-12-09 08:00 - 2026-12-09 20:00)"
        );
        notification.event = DeliveryEvent::RuleCreated;
        notification.previousWindow = None;
        assert_eq!(
            render(expected, &valuesOf(&notification)).unwrap(),
            "Amazon 305-6949061-6502718 (2): door rule created, 2026-12-09 15:15 - 2026-12-09 21:00"
        );
        notification.event = DeliveryEvent::RuleDeleted;
        assert_eq!(
            render(done, &valuesOf(&notification)).unwrap(),
            "Amazon 305-6949061-6502718 (2): delivered, door rule deleted"
        );
    }

    #[test]
    fn aDeletedRuleSaysWhereTheDeliveryReportWasFound() {
        let sentAt = sentAt();
        let window = window();
        let mut notification = DeliveryNotification {
            event: DeliveryEvent::RuleDeleted,
            carrier: "Amazon",
            trackingNumber: "305-8710311-8675537 (3)",
            deliveryId: "305-8710311-8675537",
            foundIn: FoundIn {
                sourceName: "mail[mail.example.de/Inbox]",
                itemTitle: "Zugestellt: \"Makimoo Kopfkissen\"",
                itemSender: "Amazon.de <shipment-tracking@amazon.de>",
                itemSentAt: sentAt,
            },
            ruleId: 42,
            ruleName: "Amazon 305-8710311-8675537 (3)",
            window: &window,
            previousWindow: None,
            remainingRules: Some(2),
            packages: Some(PackageProgress { delivered: 1, total: 3 }),
        };
        // The long `bodyDeliveryDone` of older configs, with what a deleted rule can tell.
        let template = "Delivery for {carrier} tracking number {trackingNumber} has been {partialFlag}completed\n\
                        AutoBuzz-Rule \"{ruleName}\" (id {ruleId}) was removed in Doorbell-Server. {deliveryStatus}\n\
                        Found in: {source}, \"{itemTitle}\" from {itemSender}, {itemDate}.";
        assert_eq!(
            render(template, &valuesOf(&notification)).unwrap(),
            "Delivery for Amazon tracking number 305-8710311-8675537 (3) has been partially completed\n\
             AutoBuzz-Rule \"Amazon 305-8710311-8675537 (3)\" (id 42) was removed in Doorbell-Server. 1 of 3 packages \
             received for this delivery\nFound in: mail[mail.example.de/Inbox], \"Zugestellt: \"Makimoo Kopfkissen\"\" \
             from Amazon.de <shipment-tracking@amazon.de>, 2026-12-09 17:26."
        );

        // The last package of the order: completed, without the word.
        notification.packages = Some(PackageProgress { delivered: 3, total: 3 });
        assert_eq!(
            render("has been {partialFlag}completed. {deliveryStatus}", &valuesOf(&notification)).unwrap(),
            "has been completed. This delivery is completed"
        );
    }
}
