use crate::configStore::ConfigStore;
use crate::crawlers::deliveryWindow::DeliveryWindow;
use crate::logger::eventTypes::{LogEvent, LogEventType};
use crate::notifications::createSink;
use crate::notifications::sink::{Notification, NotificationSink};
use crate::notifications::template::{NotificationValues, validate};

use chrono::{DateTime, Local};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{error, info};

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
            logText: format!("delivery {} ({})", notification.deliveryId, notification.window),
        };
        self.pending.lock().unwrap().push(pending);
    }

    /// Sends everything collected since the last call as one message to every sink, with `footer` at
    /// its end. Nothing is sent if nothing was collected. Errors are logged, never propagated; what
    /// could not be sent is dropped, as a retry would repeat it in the next message that does go out.
    pub async fn flush(&self, footer: &str) {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        if pending.is_empty() {
            return;
        }
        let logText = pending.iter().map(|p| p.logText.as_str()).collect::<Vec<_>>().join(", ");
        let notifications: Vec<Notification> = pending.into_iter().map(|p| p.notification).collect();

        for sink in &self.sinks {
            match sink.send(&notifications, footer).await {
                Ok(()) => {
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
        .set("trackingNumber", notification.deliveryId)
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

/// Handed to the reconciler, which does not need to know how many sinks there are.
pub type SharedNotifier = Arc<Notifier>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::template::render;
    use chrono::TimeZone;

    #[test]
    fn aDeletedRuleSaysWhereTheDeliveryReportWasFound() {
        let sentAt = Local.with_ymd_and_hms(2026, 12, 9, 17, 26, 0).unwrap();
        let window = DeliveryWindow {
            from: Local.with_ymd_and_hms(2026, 12, 9, 8, 0, 0).unwrap(),
            to: Local.with_ymd_and_hms(2026, 12, 9, 20, 0, 0).unwrap(),
        };
        let mut notification = DeliveryNotification {
            event: DeliveryEvent::RuleDeleted,
            carrier: "Amazon",
            deliveryId: "305-8710311-8675537 (3)",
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
        // `bodyDeliveryDone` of the configs, verbatim.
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
