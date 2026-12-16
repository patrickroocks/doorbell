use crate::common::AppInfo;
use crate::configStore::{MailSecurity, MailSinkConfig};
use crate::notifications::notifier::DeliveryEvent;
use crate::notifications::sink::{MessageThread, Notification, NotificationSink, SendFuture, SinkError};
use crate::notifications::template::render;

use chrono::{Datelike, Local};
use lettre::message::header::ContentType;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use tracing::debug;

/// Notification sink that sends a mail over SMTP.
///
/// All notifications of a poll cycle go out as one mail, so an order split into several packages does
/// not flood the inbox. The transport is built once and reused: `AsyncSmtpTransport` holds a
/// connection pool.
pub struct MailSink {
    cfg: MailSinkConfig,
    transport: AsyncSmtpTransport<Tokio1Executor>,
}

impl MailSink {
    /// Builds the sink. Fails on a server name or a TLS setup the transport cannot be built from -
    /// which is a config error, so it is reported at startup.
    pub fn new(cfg: MailSinkConfig) -> Result<Self, String> {
        let builder = match cfg.security {
            // Connect plain and upgrade; lettre refuses to send the credentials if the server does
            // not offer STARTTLS, so the password cannot leak by accident.
            MailSecurity::Starttls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&cfg.server),
            MailSecurity::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.server),
            MailSecurity::None => Ok(AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&cfg.server)),
        }
        .map_err(|e| format!("{}: {}", cfg.server, e))?;

        let mut builder = builder.port(cfg.port);
        // No user means an unauthenticated relay - sending the empty string as a password would be
        // rejected by every server that does want credentials.
        if !cfg.user.is_empty() {
            builder = builder.credentials(Credentials::new(cfg.user.clone(), cfg.pass.clone()));
        }

        Ok(MailSink {
            cfg,
            transport: builder.build(),
        })
    }
}

/// Builds the mail from the templates and the notifications of this poll cycle.
///
/// A mail about a delivery that has had one before replies to the first: `In-Reply-To` and
/// `References` are what Thunderbird and most other clients thread by, whatever the subject says.
fn buildMessage(cfg: &MailSinkConfig, notifications: &[Notification], footer: &str, thread: &MessageThread) -> Result<Message, SinkError> {
    let (subject, body) = composeMail(cfg, notifications, footer)?;
    let mut builder = Message::builder().message_id(Some(thread.messageId.clone()));
    if let Some(first) = &thread.replyTo {
        builder = builder.in_reply_to(first.clone()).references(first.clone());
    }
    builder
        .from(cfg.from.parse().map_err(|e| SinkError::Message(format!("from \"{}\": {}", cfg.from, e)))?)
        .to(cfg.to.parse().map_err(|e| SinkError::Message(format!("to \"{}\": {}", cfg.to, e)))?)
        .subject(subject)
        // The bodies are plain text with real line breaks; saying so keeps the mail readable.
        .header(ContentType::TEXT_PLAIN)
        .body(body)
        .map_err(|e| SinkError::Message(e.to_string()))
}

/// Subject and body of the one mail of a poll cycle.
///
/// The subject is rendered for the first notification; with more than one it says how many more the
/// mail carries. The body has the rendered body of every notification, with an empty line between
/// them so each one stands on its own, the footer after another empty line, and the signature.
fn composeMail(cfg: &MailSinkConfig, notifications: &[Notification], footer: &str) -> Result<(String, String), SinkError> {
    let first = notifications.first().ok_or_else(|| SinkError::Message("no notification to send".to_string()))?;
    let mut subject = render(&cfg.subject, &first.values).map_err(|e| SinkError::Message(format!("subject: {}", e)))?;
    if notifications.len() > 1 {
        subject.push_str(&format!(" (+{} more)", notifications.len() - 1));
    }

    let mut bodies = Vec::with_capacity(notifications.len());
    for notification in notifications {
        let bodyTemplate = match notification.event {
            DeliveryEvent::RuleCreated | DeliveryEvent::RuleMoved => &cfg.bodyDeliveryExpected,
            DeliveryEvent::RuleDeleted => &cfg.bodyDeliveryDone,
        };
        let body = render(bodyTemplate, &notification.values).map_err(|e| SinkError::Message(format!("body: {}", e)))?;
        // A template ending in a line break would otherwise widen the gap to the next one.
        bodies.push(body.trim_end().to_string());
    }
    if !footer.is_empty() {
        bodies.push(footer.to_string());
    }
    Ok((subject, format!("{}\n\n{}", bodies.join("\n\n"), signature())))
}

/// The mail signature, the same lines as the footer of the web UI. "-- " with its trailing space is
/// the signature separator mail clients recognize (RFC 3676), so they can show it greyed out.
fn signature() -> String {
    format!(
        "-- \n{} - \u{a9} {} Patrick Roocks\n{}",
        AppInfo::getNameAndVersion(),
        Local::now().year(),
        AppInfo::getBuildTimeInfo()
    )
}

impl NotificationSink for MailSink {
    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn send(&self, notifications: &[Notification], footer: &str, thread: &MessageThread) -> SendFuture<'_> {
        let message = buildMessage(&self.cfg, notifications, footer, thread);
        Box::pin(async move {
            let message = message?;
            self.transport.send(message).await.map_err(|e| SinkError::Send(e.to_string()))?;
            debug!("Sink {}: mail sent to {}", self.cfg.name, self.cfg.to);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::template::NotificationValues;

    fn testConfig() -> MailSinkConfig {
        MailSinkConfig {
            name: "test".to_string(),
            server: "localhost".to_string(),
            port: 25,
            user: String::new(),
            pass: String::new(),
            security: MailSecurity::None,
            from: "doorbell@example.com".to_string(),
            to: "me@example.com".to_string(),
            subject: "[Doorbell] {carrier} - {trackingNumber}".to_string(),
            bodyDeliveryExpected: "Rule {event} for {trackingNumber}\nFound in: {source}, \"{itemTitle}\" from {itemSender}, {itemDate}\n"
                .to_string(),
            bodyDeliveryDone: "Rule deleted for {trackingNumber}".to_string(),
        }
    }

    fn notification(event: DeliveryEvent, trackingNumber: &str) -> Notification {
        let values = NotificationValues::new()
            .set(
                "event",
                if event == DeliveryEvent::RuleCreated {
                    "created"
                } else {
                    "deleted"
                },
            )
            .set("carrier", "Amazon")
            .set("trackingNumber", trackingNumber)
            .set("source", "mail[imap.example.com/Inbox]")
            .set("itemTitle", "In Zustellung")
            .set("itemSender", "shipment-tracking@amazon.de")
            .set("itemDate", "2026-12-09 11:38");
        Notification { event, values }
    }

    #[test]
    fn oneNotificationIsOneMailAsBefore() {
        let (subject, body) = composeMail(&testConfig(), &[notification(DeliveryEvent::RuleCreated, "302-1 (1)")], "").unwrap();
        assert_eq!(subject, "[Doorbell] Amazon - 302-1 (1)");
        assert_eq!(
            body,
            format!(
                "Rule created for 302-1 (1)\nFound in: mail[imap.example.com/Inbox], \"In Zustellung\" from \
                 shipment-tracking@amazon.de, 2026-12-09 11:38\n\n{}",
                signature()
            )
        );
    }

    #[test]
    fn aPollCycleSendsAllItsNotificationsInOneMail() {
        let notifications = [
            notification(DeliveryEvent::RuleCreated, "302-1 (1)"),
            notification(DeliveryEvent::RuleDeleted, "302-1 (2)"),
            notification(DeliveryEvent::RuleCreated, "302-1 (3)"),
        ];
        let footer = "Next active delivery window: 2026-12-10 08:00 - 2026-12-10 20:00";
        let (subject, body) = composeMail(&testConfig(), &notifications, footer).unwrap();
        assert_eq!(subject, "[Doorbell] Amazon - 302-1 (1) (+2 more)");
        let parts: Vec<&str> = body.split("\n\n").collect();
        assert_eq!(parts.len(), 5, "{}", body);
        assert!(parts[0].starts_with("Rule created for 302-1 (1)\n"), "{}", parts[0]);
        // Each notification gets the body of its own event.
        assert_eq!(parts[1], "Rule deleted for 302-1 (2)");
        assert!(parts[2].starts_with("Rule created for 302-1 (3)\n"), "{}", parts[2]);
        // The footer after an empty line of its own, then the signature.
        assert_eq!(parts[3], footer);
        assert_eq!(parts[4], signature());
    }

    fn headersOf(thread: &MessageThread) -> String {
        let message = buildMessage(&testConfig(), &[notification(DeliveryEvent::RuleCreated, "302-1 (1)")], "", thread).unwrap();
        let formatted = String::from_utf8(message.formatted()).unwrap();
        formatted.split("\r\n\r\n").next().unwrap().to_string()
    }

    #[test]
    fn aLaterMailRepliesToTheFirstOneAboutTheDelivery() {
        let first = headersOf(&MessageThread {
            messageId: "<first@delivery2door.local>".to_string(),
            replyTo: None,
        });
        assert!(first.contains("Message-ID: <first@delivery2door.local>\r\n"), "{}", first);
        assert!(!first.contains("In-Reply-To"), "{}", first);
        assert!(!first.contains("References"), "{}", first);

        let later = headersOf(&MessageThread {
            messageId: "<later@delivery2door.local>".to_string(),
            replyTo: Some("<first@delivery2door.local>".to_string()),
        });
        assert!(later.contains("Message-ID: <later@delivery2door.local>\r\n"), "{}", later);
        assert!(later.contains("In-Reply-To: <first@delivery2door.local>\r\n"), "{}", later);
        assert!(later.contains("References: <first@delivery2door.local>\r\n"), "{}", later);
    }

    #[test]
    fn theSignatureIsTheWebUiFooter() {
        let lines: Vec<String> = signature().lines().map(str::to_string).collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "-- ");
        assert!(
            lines[1].starts_with(&format!("Delivery2Door v{} - \u{a9} ", AppInfo::VERSION)),
            "{}",
            lines[1]
        );
        assert!(lines[1].ends_with(" Patrick Roocks"), "{}", lines[1]);
        assert!(lines[2].starts_with("Build time: "), "{}", lines[2]);
    }
}
