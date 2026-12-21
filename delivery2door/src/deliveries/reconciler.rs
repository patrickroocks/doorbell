use crate::configStore::RuleCreationConfig;
use crate::crawlers::crawler::DeliveryAnnouncement as FoundAnnouncement;
use crate::crawlers::deliveryWindow::DeliveryWindow;
use crate::deliveries::announcementStore::{AnnouncementState, AnnouncementStore, DeliveryAnnouncement};
use crate::deliveries::nextWindow::describeNextWindow;
use crate::deliveries::packagePlanner::{BlockOrigin, PackagePlan, RuleAction, packageLabel, planAnnouncement, planDelivery};
use crate::deliveries::ruleMapper::ruleSpecForWindow;
use crate::deliveries::statusTable::{DeliveryStatus, renderStatusTables, windowText};
use crate::doorbell::ruleApiClient::{ApiError, RuleApiClient};
use crate::logger::eventTypes::{LogEvent, LogEventType};
use crate::notifications::notifier::{DeliveryEvent, DeliveryNotification, FoundIn, PackageProgress, SharedNotifier};

use chrono::{DateTime, Local};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{debug, error, info};

/*
Reconciler implementation
-------------------------

Keeps the rules of the doorbell service in sync with what the sources announced: one rule per delivery
id, created when the delivery is first seen and refined when a later mail knows more.

The store's window is the one the doorbell service *knows*. Comparing the parsed window against it is
what keeps this idempotent - without it, every poll cycle would send the same rule again.

A delivery whose window has passed becomes `Done` and is never turned into a rule again. That is what
makes an old mail harmless: the doorbell deletes such a rule immediately anyway (`deleteAtEnd`), and
after a restart every mail looks new.

A delivery whose rule could not be created - the doorbell service was down - is stored all the same,
without a rule id, so it is visible in the web UI. The next mail about it tries again.

A crawler in block mode (Amazon) reports packages with their products instead. What a block means for
the packages of an order is decided by the `packagePlanner`; this only carries the plan out: one rule
per package, moved, renamed and deleted as the mails say.
*/
/// Where an announcement came from, and what the rule it produces is named after.
pub struct AnnouncementOrigin<'a> {
    pub sourceName: &'a str,
    pub crawlerName: &'a str,
    /// Prefix of the rule name, from the crawler that found the announcement.
    pub namePrefix: &'a str,
    /// The item the announcement was found in, for the log.
    pub itemDescription: &'a str,
    /// Title and sender of that item, for the notifications.
    pub itemTitle: &'a str,
    pub itemSender: &'a str,
    /// When the item was written. A package remembers it, so an older mail read again cannot undo
    /// what a newer one said.
    pub sentAt: DateTime<Local>,
}

impl<'a> AnnouncementOrigin<'a> {
    /// What a notification says about where the delivery was found.
    fn foundIn(&self) -> FoundIn<'a> {
        FoundIn {
            sourceName: self.sourceName,
            itemTitle: self.itemTitle,
            itemSender: self.itemSender,
            itemSentAt: self.sentAt,
        }
    }
}

/// What handling the announcements of one item came to.
#[derive(Debug, Default)]
pub struct ItemOutcome {
    /// Whether the doorbell service took every change the item caused. If not, the item must stay
    /// where it is: reading it again (after an update, or a re-scan) is what retries.
    pub settled: bool,
    /// What happened, one entry per delivery or package, e.g. "302-1111111-1111111 (2): window
    /// updated" - the "Processing result" of the web UI.
    pub results: Vec<String>,
}

pub struct Reconciler {
    store: AnnouncementStore,
    /// Shared with the HTTP server, which uses the same client to report whether the doorbell can be
    /// reached - one connection pool, one place where the base URL and the token come from.
    client: Arc<RuleApiClient>,
    ruleCreation: RuleCreationConfig,
    notifier: SharedNotifier,
    logTx: mpsc::Sender<LogEvent>,
    /// How many calls to the doorbell service failed so far. Only compared before and after an item,
    /// see `handleAnnouncements`.
    apiFailures: AtomicUsize,
    /// What the item being handled came to so far, see `noteResult`. Like `apiFailures` only
    /// meaningful within `handleAnnouncements`.
    itemResults: Mutex<Vec<String>>,
}

impl Reconciler {
    pub fn new(
        store: AnnouncementStore,
        client: Arc<RuleApiClient>,
        ruleCreation: RuleCreationConfig,
        notifier: SharedNotifier,
        logTx: mpsc::Sender<LogEvent>,
    ) -> Self {
        Reconciler {
            store,
            client,
            ruleCreation,
            notifier,
            logTx,
            apiFailures: AtomicUsize::new(0),
            itemResults: Mutex::new(Vec::new()),
        }
    }

    /// Handles the announcements found in one item, in the order the crawler reported them.
    ///
    /// Items reach this in arrival order, so for two mails about the same parcel the later one wins -
    /// which is what a postponed delivery needs, even though its window may be wider.
    ///
    /// Returns whether the doorbell service took every change the item caused, and what the item
    /// came to.
    pub async fn handleAnnouncements(
        &self,
        origin: &AnnouncementOrigin<'_>,
        announcements: &[FoundAnnouncement],
        now: DateTime<Local>,
    ) -> ItemOutcome {
        // Only the poll service calls this, one item after the other, so nothing else counts meanwhile.
        let failuresBefore = self.apiFailures.load(Ordering::Relaxed);
        self.itemResults.lock().unwrap().clear();
        for announcement in announcements {
            if announcement.products.is_empty() {
                self.handleOne(origin, announcement, now).await;
            } else {
                self.handlePackage(origin, announcement, now).await;
            }
        }
        ItemOutcome {
            settled: self.apiFailures.load(Ordering::Relaxed) == failuresBefore,
            results: std::mem::take(&mut *self.itemResults.lock().unwrap()),
        }
    }

    /// Remembers what the item being handled did to a delivery or package, for its processing result.
    /// The same note twice - several blocks of one package - is kept once.
    fn noteResult(&self, label: &str, what: &str) {
        let note = format!("{}: {}", label, what);
        let mut results = self.itemResults.lock().unwrap();
        if !results.contains(&note) {
            results.push(note);
        }
    }

    fn resultCount(&self) -> usize {
        self.itemResults.lock().unwrap().len()
    }

    /// Sends the notifications collected since the last call - one message per sink. Called by the
    /// poll service at the end of every cycle.
    ///
    /// Every message ends with the status of every article of the deliveries it talks about, and with
    /// when the door opens next: the windows of all rules the doorbell has now, after everything this
    /// cycle changed.
    pub async fn sendNotifications(&self, now: DateTime<Local>) {
        let windows: Vec<DeliveryWindow> = self
            .store
            .all()
            .into_iter()
            .filter(|entry| entry.state == AnnouncementState::Active && entry.ruleId.is_some())
            .map(|entry| entry.window)
            .collect();
        let nextWindow = format!("Next active delivery window: {}", describeNextWindow(&windows, now));
        self.notifier
            .flush(&self.store, |deliveries| {
                let packages: Vec<Vec<DeliveryAnnouncement>> =
                    deliveries.iter().map(|delivery| self.store.packagesOf(&delivery.deliveryId)).collect();
                let statuses: Vec<DeliveryStatus<'_>> = deliveries
                    .iter()
                    .zip(&packages)
                    .map(|(delivery, packages)| DeliveryStatus {
                        carrier: &delivery.carrier,
                        deliveryId: &delivery.deliveryId,
                        packages,
                    })
                    .collect();
                let tables = renderStatusTables(&statuses, now);
                if tables.is_empty() {
                    nextWindow
                } else {
                    format!("{}\n\n{}", tables, nextWindow)
                }
            })
            .await;
    }

    /// The rule name prefix: from the crawler, so an Amazon parcel is not named after DHL.
    fn namePrefixOf<'a>(&'a self, origin: &AnnouncementOrigin<'a>) -> &'a str {
        if origin.namePrefix.trim().is_empty() {
            self.ruleCreation.namePrefix.as_str()
        } else {
            origin.namePrefix
        }
    }

    async fn handleOne(&self, origin: &AnnouncementOrigin<'_>, announcement: &FoundAnnouncement, now: DateTime<Local>) {
        let deliveryId = &announcement.deliveryId;
        let Some(window) = &announcement.window else {
            // A delivery id without a date is not actionable: there is no window to open the door in.
            debug!("Delivery {} has no announced window, nothing to do", deliveryId);
            self.noteResult(deliveryId, "no delivery window found");
            return;
        };

        // A delivery id that is tracked by its packages (an order) is not one package without products.
        if self.store.packagesOf(deliveryId).iter().any(|package| !package.products.is_empty()) {
            debug!(
                "Delivery {} is tracked by its packages, ignoring an announcement without products",
                deliveryId
            );
            return;
        }

        let known = self.store.get(deliveryId, 1);
        match &known {
            // The delivery is over. Its mails stay in the folder, and they must never bring it back.
            Some(entry) if entry.state == AnnouncementState::Done => {
                debug!("Delivery {} is already done, ignoring the announcement", deliveryId);
                self.noteResult(deliveryId, "already done");
                return;
            }
            // Exactly what the doorbell service already knows. Without a rule it knows nothing, so that
            // case goes on and tries to create one.
            Some(entry) if entry.ruleId.is_some() && entry.window == *window => {
                debug!("Delivery {} is unchanged, no call to the doorbell service", deliveryId);
                self.noteResult(deliveryId, "unchanged");
                return;
            }
            _ => {}
        }

        // A window that has already ended is not worth a rule. Reached after a restart, when every
        // mail looks new again.
        let namePrefix = self.namePrefixOf(origin);
        let spec = match ruleSpecForWindow(deliveryId, namePrefix, window, &self.ruleCreation, now) {
            Ok(spec) => spec,
            Err(e) => {
                debug!("Delivery {} not turned into a rule: {}", deliveryId, e);
                self.noteResult(deliveryId, &format!("no rule, {}", e));
                self.logEvent(
                    LogEventType::DeliveryNotUsable,
                    format!("Delivery {}: {} ({})", deliveryId, e, window),
                )
                .await;
                // If it was tracked, it is over now - otherwise it is not tracked at all.
                if known.is_some() {
                    self.store.setState(deliveryId, 1, AnnouncementState::Done, now);
                }
                return;
            }
        };

        match &known {
            Some(entry) => match entry.ruleId {
                Some(ruleId) => self.updateRuleFor(origin, entry, ruleId, namePrefix, window, &spec, now).await,
                None => self.createRuleFor(origin, Some(entry), namePrefix, deliveryId, window, &spec, now).await,
            },
            None => self.createRuleFor(origin, None, namePrefix, deliveryId, window, &spec, now).await,
        }
    }

    /// First mail about this delivery, or one about a delivery still without a rule (`previous`):
    /// create the rule and remember which one it is.
    ///
    /// The delivery is stored even if the doorbell service cannot be reached - without a rule id, so
    /// the web UI shows it and the next mail about it tries again.
    #[allow(clippy::too_many_arguments)]
    async fn createRuleFor(
        &self,
        origin: &AnnouncementOrigin<'_>,
        previous: Option<&DeliveryAnnouncement>,
        // Which carrier the rule is named after, already resolved against the fallback.
        carrier: &str,
        deliveryId: &str,
        window: &DeliveryWindow,
        spec: &crate::doorbell::ruleApiClient::RuleSpec,
        now: DateTime<Local>,
    ) {
        // A retry is not a new announcement.
        if previous.is_none() {
            self.logEvent(
                LogEventType::DeliveryFound,
                format!("Delivery {} for {} ({})", deliveryId, window, origin.itemDescription),
            )
            .await;
        }

        let created = self.client.createRule(spec).await;
        self.store.upsert(&DeliveryAnnouncement {
            deliveryId: deliveryId.to_string(),
            packageNo: 1,
            sourceName: origin.sourceName.to_string(),
            crawlerName: origin.crawlerName.to_string(),
            ruleId: created.as_ref().ok().copied(),
            window: window.clone(),
            state: AnnouncementState::Active,
            products: Vec::new(),
            firstSeen: previous.map_or(now, |entry| entry.firstSeen),
            lastUpdated: now,
            announcedAt: origin.sentAt,
        });

        match created {
            Ok(ruleId) => {
                info!("Delivery {}: created doorbell rule {} for {}", deliveryId, ruleId, window);
                self.noteResult(deliveryId, &format!("rule created, {}", windowText(window)));
                self.logEvent(
                    LogEventType::RuleCreated,
                    format!("Rule {} for delivery {} ({})", ruleId, deliveryId, window),
                )
                .await;

                // Only now, with the rule in place and remembered: a notification about a rule that
                // could not be stored would be a lie.
                self.notifier.notify(&DeliveryNotification {
                    event: DeliveryEvent::RuleCreated,
                    carrier,
                    trackingNumber: deliveryId,
                    deliveryId,
                    foundIn: origin.foundIn(),
                    ruleId,
                    ruleName: &spec.name,
                    window,
                    previousWindow: None,
                    remainingRules: None,
                    packages: None,
                });
            }
            Err(e) => {
                // Stored without a rule id. The mail is already recorded as processed, so the retry
                // happens with the next *new* mail about this delivery - or after an update, which
                // reads the mails of the day again. A longer outage needs a re-scan.
                error!("Delivery {}: could not create the doorbell rule: {}", deliveryId, e);
                self.noteResult(deliveryId, "rule not created, doorbell service failed");
                self.apiFailed(format!("Creating a rule for delivery {} failed: {}", deliveryId, e)).await;
            }
        }
    }

    /// A later mail knows more: move the existing rule `ruleId` to the new window.
    #[allow(clippy::too_many_arguments)]
    async fn updateRuleFor(
        &self,
        origin: &AnnouncementOrigin<'_>,
        entry: &DeliveryAnnouncement,
        ruleId: i64,
        carrier: &str,
        window: &DeliveryWindow,
        spec: &crate::doorbell::ruleApiClient::RuleSpec,
        now: DateTime<Local>,
    ) {
        match self.client.updateRule(ruleId, spec).await {
            Ok(()) => {
                self.store.setWindow(&entry.deliveryId, entry.packageNo, window, now);
                info!(
                    "Delivery {}: doorbell rule {} moved from {} to {}",
                    entry.deliveryId, ruleId, entry.window, window
                );
                self.noteResult(&entry.deliveryId, &format!("window updated, {}", windowText(window)));
                self.logEvent(
                    LogEventType::DeliveryWindowChanged,
                    format!("Delivery {}: {} -> {}", entry.deliveryId, entry.window, window),
                )
                .await;
                self.logEvent(
                    LogEventType::RuleUpdated,
                    format!("Rule {} for delivery {} now covers {}", ruleId, entry.deliveryId, window),
                )
                .await;

                self.notifier.notify(&DeliveryNotification {
                    event: DeliveryEvent::RuleMoved,
                    carrier,
                    trackingNumber: &entry.deliveryId,
                    deliveryId: &entry.deliveryId,
                    foundIn: origin.foundIn(),
                    ruleId,
                    ruleName: &spec.name,
                    window,
                    previousWindow: Some(&entry.window),
                    remainingRules: None,
                    packages: None,
                });
            }
            // The rule is gone - deleted at the end of its lifetime, or by hand. Recreating it would
            // resurrect a delivery that the doorbell service already considers over.
            Err(ApiError::NotFound) => {
                self.store.setState(&entry.deliveryId, entry.packageNo, AnnouncementState::Done, now);
                info!(
                    "Delivery {}: doorbell rule {} no longer exists, the delivery counts as done",
                    entry.deliveryId, ruleId
                );
                self.noteResult(&entry.deliveryId, "rule gone, delivery done");
                self.logEvent(
                    LogEventType::RuleGone,
                    format!("Rule {} for delivery {} no longer exists", ruleId, entry.deliveryId),
                )
                .await;
            }
            Err(e) => {
                // The entry keeps its old window, so the next attempt sees the difference again.
                error!(
                    "Delivery {}: could not update the doorbell rule {}: {}",
                    entry.deliveryId, ruleId, e
                );
                self.noteResult(&entry.deliveryId, "window not updated, doorbell service failed");
                self.apiFailed(format!("Updating rule {} for delivery {} failed: {}", ruleId, entry.deliveryId, e)).await;
            }
        }
    }

    /// Closes the deliveries whose window has passed. Their rules are deleted by the doorbell service
    /// itself; this only stops the announcements from being reconsidered.
    ///
    /// A package with products only expires: no mail said it was delivered, so it is late, and a
    /// later mail with a new window brings it back.
    /// Forgets the deliveries whose windows all ended before `cutoff`. Returns how many packages went.
    pub fn forgetEndedBefore(&self, cutoff: DateTime<Local>) -> usize {
        self.store.deleteEndedBefore(cutoff)
    }

    pub async fn closePassedDeliveries(&self, now: DateTime<Local>) {
        for entry in self.store.activeAndPassed(now) {
            let label = self.labelOf(&entry.deliveryId, entry.packageNo);
            if entry.products.is_empty() {
                self.store.setState(&entry.deliveryId, entry.packageNo, AnnouncementState::Done, now);
                self.logEvent(LogEventType::DeliveryDone, format!("Delivery {} ({}) is over", label, entry.window)).await;
            } else {
                self.store.setState(&entry.deliveryId, entry.packageNo, AnnouncementState::Expired, now);
                self.logEvent(
                    LogEventType::DeliveryDone,
                    format!("Package {} ({}) is over without a delivery report", label, entry.window),
                )
                .await;
            }
        }
    }

    // ---------------------------- Packages (block mode) ----------------------------

    /// One block of a mail in block mode: plan what it means for the order's packages, carry it out.
    async fn handlePackage(&self, origin: &AnnouncementOrigin<'_>, announcement: &FoundAnnouncement, now: DateTime<Local>) {
        let deliveryId = &announcement.deliveryId;
        let packages = self.store.packagesOf(deliveryId);
        let blockOrigin = BlockOrigin {
            sourceName: origin.sourceName,
            crawlerName: origin.crawlerName,
        };
        let plan = if announcement.delivered {
            planDelivery(&packages, deliveryId, &announcement.products, &blockOrigin, origin.sentAt, now)
        } else if let Some(window) = &announcement.window {
            planAnnouncement(
                &packages,
                deliveryId,
                &announcement.products,
                window,
                &blockOrigin,
                origin.sentAt,
                now,
            )
        } else {
            debug!("Package of {} has no announced window, nothing to do", deliveryId);
            self.noteResult(deliveryId, "no delivery window found");
            return;
        };
        if plan.packages.is_empty() {
            debug!("Package of {} is unchanged ({})", deliveryId, origin.itemDescription);
            self.noteResult(
                deliveryId,
                if announcement.delivered {
                    "delivery already known"
                } else {
                    "unchanged"
                },
            );
            return;
        }
        let resultsBefore = self.resultCount();
        self.executePlan(origin, deliveryId, &packages, plan, now).await;
        // A plan without a rule to touch: the same mail read again, or a package of a window already over.
        if self.resultCount() == resultsBefore {
            let passed = announcement.window.as_ref().is_some_and(|window| !announcement.delivered && window.to <= now);
            self.noteResult(
                deliveryId,
                if passed {
                    "no rule, the delivery window has already ended"
                } else {
                    "unchanged"
                },
            );
        }
    }

    /// Carries out a plan: the doorbell calls first, then the packages are stored as they turned out.
    async fn executePlan(
        &self,
        origin: &AnnouncementOrigin<'_>,
        deliveryId: &str,
        before: &[DeliveryAnnouncement],
        plan: PackagePlan,
        now: DateTime<Local>,
    ) {
        let PackagePlan { mut packages, actions } = plan;
        let isNew = |packageNo: u32| !before.iter().any(|p| p.packageNo == packageNo);
        let packageCount = before.len() + packages.iter().filter(|p| isNew(p.packageNo)).count();
        let namePrefix = self.namePrefixOf(origin);

        for package in packages.iter().filter(|p| isNew(p.packageNo) && p.state == AnnouncementState::Active) {
            let label = packageLabel(deliveryId, package.packageNo, packageCount);
            self.logEvent(
                LogEventType::DeliveryFound,
                format!("Package {} for {} ({})", label, package.window, origin.itemDescription),
            )
            .await;
        }

        let mut deleted: Vec<(u32, i64)> = Vec::new();
        for action in actions {
            match action {
                RuleAction::Create { packageNo } => {
                    let package = findPackage(&mut packages, packageNo);
                    self.createPackageRule(origin, package, namePrefix, packageCount, now).await;
                }
                RuleAction::Move {
                    packageNo,
                    ruleId,
                    previousWindow,
                    revive,
                } => {
                    let package = findPackage(&mut packages, packageNo);
                    self.movePackageRule(origin, package, ruleId, &previousWindow, revive, namePrefix, packageCount, now).await;
                }
                RuleAction::Rename { packageNo, ruleId } => {
                    let package = findPackage(&mut packages, packageNo);
                    self.renamePackageRule(package, ruleId, namePrefix, packageCount, now).await;
                }
                RuleAction::Delete {
                    packageNo,
                    ruleId,
                    delivered,
                } => {
                    let label = packageLabel(deliveryId, packageNo, packageCount);
                    match self.client.deleteRule(ruleId).await {
                        Ok(()) => {
                            info!("Package {}: doorbell rule {} deleted", label, ruleId);
                            let why = if delivered {
                                "delivered"
                            } else {
                                "its products come with another package"
                            };
                            if !delivered {
                                self.noteResult(&label, "rule deleted, products moved to another package");
                            }
                            self.logEvent(
                                LogEventType::RuleDeleted,
                                format!("Rule {} for package {} deleted: {}", ruleId, label, why),
                            )
                            .await;
                            if delivered {
                                deleted.push((packageNo, ruleId));
                            }
                        }
                        Err(e) => {
                            // The rule stays until the end of its window, when the doorbell deletes it.
                            error!("Package {}: could not delete the doorbell rule {}: {}", label, ruleId, e);
                            self.noteResult(&label, "rule not deleted, doorbell service failed");
                            self.apiFailed(format!("Deleting rule {} for package {} failed: {}", ruleId, label, e)).await;
                        }
                    }
                }
            }
        }

        for package in packages.iter().filter(|p| p.state == AnnouncementState::Delivered) {
            let wasDelivered = before.iter().any(|old| old.packageNo == package.packageNo && old.state == AnnouncementState::Delivered);
            if !wasDelivered {
                let label = packageLabel(deliveryId, package.packageNo, packageCount);
                self.noteResult(&label, "delivered");
                self.logEvent(
                    LogEventType::PackageDelivered,
                    format!("Package {} delivered ({})", label, origin.itemDescription),
                )
                .await;
            }
        }
        self.store.save(&packages);

        // Only now the count of what is left is true.
        let packagesAfter = self.store.packagesOf(deliveryId);
        let remaining = packagesAfter.iter().filter(|p| p.state == AnnouncementState::Active && p.ruleId.is_some()).count();
        // The order is complete when no package is still on its way - announced, or late without a
        // delivery report. A `Done` package is not counted: its products went with another one.
        let progress = PackageProgress {
            delivered: packagesAfter.iter().filter(|p| p.state == AnnouncementState::Delivered).count(),
            total: packagesAfter
                .iter()
                .filter(|p| {
                    matches!(
                        p.state,
                        AnnouncementState::Active | AnnouncementState::Expired | AnnouncementState::Delivered
                    )
                })
                .count(),
        };
        for (packageNo, ruleId) in deleted {
            let Some(package) = packages.iter().find(|p| p.packageNo == packageNo) else {
                continue;
            };
            let label = packageLabel(deliveryId, packageNo, packageCount);
            let ruleName = crate::deliveries::ruleMapper::ruleName(namePrefix, &label);
            self.notifier.notify(&DeliveryNotification {
                event: DeliveryEvent::RuleDeleted,
                carrier: namePrefix,
                trackingNumber: &label,
                deliveryId,
                foundIn: origin.foundIn(),
                ruleId,
                ruleName: &ruleName,
                window: &package.window,
                previousWindow: None,
                remainingRules: Some(remaining),
                packages: Some(progress),
            });
        }
    }

    /// A package needs a rule: new, split off, brought back, or the doorbell was unreachable before.
    async fn createPackageRule(
        &self,
        origin: &AnnouncementOrigin<'_>,
        package: &mut DeliveryAnnouncement,
        namePrefix: &str,
        packageCount: usize,
        now: DateTime<Local>,
    ) {
        let label = packageLabel(&package.deliveryId, package.packageNo, packageCount);
        let spec = match ruleSpecForWindow(&label, namePrefix, &package.window, &self.ruleCreation, now) {
            Ok(spec) => spec,
            Err(e) => {
                self.noteResult(&label, &format!("no rule, {}", e));
                self.logEvent(
                    LogEventType::DeliveryNotUsable,
                    format!("Package {}: {} ({})", label, e, package.window),
                )
                .await;
                if package.window.to <= now {
                    package.state = AnnouncementState::Expired;
                }
                return;
            }
        };
        match self.client.createRule(&spec).await {
            Ok(ruleId) => {
                package.ruleId = Some(ruleId);
                info!("Package {}: created doorbell rule {} for {}", label, ruleId, package.window);
                self.noteResult(&label, &format!("rule created, {}", windowText(&package.window)));
                self.logEvent(
                    LogEventType::RuleCreated,
                    format!("Rule {} for package {} ({})", ruleId, label, package.window),
                )
                .await;
                self.notifier.notify(&DeliveryNotification {
                    event: DeliveryEvent::RuleCreated,
                    carrier: namePrefix,
                    trackingNumber: &label,
                    deliveryId: &package.deliveryId,
                    foundIn: origin.foundIn(),
                    ruleId,
                    ruleName: &spec.name,
                    window: &package.window,
                    previousWindow: None,
                    remainingRules: None,
                    packages: None,
                });
            }
            Err(e) => {
                // Stored without a rule id; the next mail about the package tries again.
                package.ruleId = None;
                error!("Package {}: could not create the doorbell rule: {}", label, e);
                self.noteResult(&label, "rule not created, doorbell service failed");
                self.apiFailed(format!("Creating a rule for package {} failed: {}", label, e)).await;
            }
        }
    }

    /// A later mail moved the package to another window.
    #[allow(clippy::too_many_arguments)]
    async fn movePackageRule(
        &self,
        origin: &AnnouncementOrigin<'_>,
        package: &mut DeliveryAnnouncement,
        ruleId: i64,
        previousWindow: &crate::crawlers::deliveryWindow::DeliveryWindow,
        revive: bool,
        namePrefix: &str,
        packageCount: usize,
        now: DateTime<Local>,
    ) {
        let label = packageLabel(&package.deliveryId, package.packageNo, packageCount);
        let spec = match ruleSpecForWindow(&label, namePrefix, &package.window, &self.ruleCreation, now) {
            Ok(spec) => spec,
            Err(e) => {
                self.noteResult(&label, &format!("window not updated, {}", e));
                self.logEvent(
                    LogEventType::DeliveryNotUsable,
                    format!("Package {}: {} ({})", label, e, package.window),
                )
                .await;
                package.window = previousWindow.clone();
                return;
            }
        };
        match self.client.updateRule(ruleId, &spec).await {
            Ok(()) => {
                info!(
                    "Package {}: doorbell rule {} moved from {} to {}",
                    label, ruleId, previousWindow, package.window
                );
                self.noteResult(&label, &format!("window updated, {}", windowText(&package.window)));
                self.logEvent(
                    LogEventType::DeliveryWindowChanged,
                    format!("Package {}: {} -> {}", label, previousWindow, package.window),
                )
                .await;
                self.notifier.notify(&DeliveryNotification {
                    event: DeliveryEvent::RuleMoved,
                    carrier: namePrefix,
                    trackingNumber: &label,
                    deliveryId: &package.deliveryId,
                    foundIn: origin.foundIn(),
                    ruleId,
                    ruleName: &spec.name,
                    window: &package.window,
                    previousWindow: Some(previousWindow),
                    remainingRules: None,
                    packages: None,
                });
            }
            // The rule of a late package was deleted at the end of its window: a new one is needed.
            Err(ApiError::NotFound) if revive => {
                package.ruleId = None;
                self.createPackageRule(origin, package, namePrefix, packageCount, now).await;
            }
            Err(ApiError::NotFound) => {
                package.ruleId = None;
                package.state = AnnouncementState::Done;
                self.noteResult(&label, "rule gone, package done");
                self.logEvent(
                    LogEventType::RuleGone,
                    format!("Rule {} for package {} no longer exists", ruleId, label),
                )
                .await;
            }
            Err(e) => {
                // The package keeps its old window, so the next mail sees the difference again.
                package.window = previousWindow.clone();
                error!("Package {}: could not update the doorbell rule {}: {}", label, ruleId, e);
                self.noteResult(&label, "window not updated, doorbell service failed");
                self.apiFailed(format!("Updating rule {} for package {} failed: {}", ruleId, label, e)).await;
            }
        }
    }

    /// The order got a second package: the first rule's name gets its number.
    async fn renamePackageRule(
        &self,
        package: &mut DeliveryAnnouncement,
        ruleId: i64,
        namePrefix: &str,
        packageCount: usize,
        now: DateTime<Local>,
    ) {
        let label = packageLabel(&package.deliveryId, package.packageNo, packageCount);
        let Ok(spec) = ruleSpecForWindow(&label, namePrefix, &package.window, &self.ruleCreation, now) else {
            // The window has passed: the rule is about to be deleted anyway.
            return;
        };
        match self.client.updateRule(ruleId, &spec).await {
            Ok(()) => {
                self.logEvent(LogEventType::RuleUpdated, format!("Rule {} renamed to \"{}\"", ruleId, spec.name)).await;
            }
            Err(ApiError::NotFound) => {
                package.ruleId = None;
                package.state = AnnouncementState::Done;
                self.logEvent(
                    LogEventType::RuleGone,
                    format!("Rule {} for package {} no longer exists", ruleId, label),
                )
                .await;
            }
            Err(e) => {
                error!("Package {}: could not rename the doorbell rule {}: {}", label, ruleId, e);
                self.apiFailed(format!("Renaming rule {} for package {} failed: {}", ruleId, label, e)).await;
            }
        }
    }

    /// Name of a package for logs: with its number if the delivery has more than one.
    fn labelOf(&self, deliveryId: &str, packageNo: u32) -> String {
        packageLabel(deliveryId, packageNo, self.store.packagesOf(deliveryId).len())
    }

    async fn logEvent(&self, eventType: LogEventType, details: String) {
        self.logTx.send(LogEvent::new(eventType, details)).await.unwrap_or_default();
    }

    /// A call to the doorbell service failed: logged, and counted for `handleAnnouncements`.
    async fn apiFailed(&self, details: String) {
        self.apiFailures.fetch_add(1, Ordering::Relaxed);
        self.logEvent(LogEventType::RuleApiFailed, details).await;
    }
}

/// The package with that number - planned actions only name packages of their own plan.
fn findPackage(packages: &mut [DeliveryAnnouncement], packageNo: u32) -> &mut DeliveryAnnouncement {
    packages.iter_mut().find(|p| p.packageNo == packageNo).expect("an action refers to a planned package")
}

/// Handed to the poll service, which does not need to know how reconciliation works.
pub type SharedReconciler = Arc<Reconciler>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::CrawlItem;
    use crate::configStore::{CrawlerConfig, DoorbellConfig};
    use crate::crawlers::crawler::Crawler;
    use crate::crawlers::deliveryWindow::WindowRules;
    use crate::crawlers::regexCrawler::RegexCrawler;
    use crate::doorbell::ruleApiClient::RuleSpec;
    use crate::notifications::notifier::Notifier;

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::routing::{post, put};
    use axum::{Json, Router};
    use chrono::{Duration, NaiveDate, TimeZone};
    use rusqlite::Connection;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    const ORDER: &str = "302-1111111-1111111";

    /// The rules of the fake doorbell service, by id.
    #[derive(Default)]
    struct FakeDoorbell {
        rules: BTreeMap<i64, RuleSpec>,
        nextId: i64,
    }

    type Doorbell = Arc<Mutex<FakeDoorbell>>;

    /// The doorbell's rule API, as far as the reconciler uses it, on a free local port.
    async fn startFakeDoorbell() -> (String, Doorbell) {
        async fn create(State(doorbell): State<Doorbell>, Json(rule): Json<RuleSpec>) -> Json<serde_json::Value> {
            let mut doorbell = doorbell.lock().unwrap();
            doorbell.nextId += 1;
            let id = doorbell.nextId;
            doorbell.rules.insert(id, rule);
            Json(serde_json::json!({ "id": id }))
        }
        async fn update(State(doorbell): State<Doorbell>, Path(id): Path<i64>, Json(rule): Json<RuleSpec>) -> StatusCode {
            match doorbell.lock().unwrap().rules.get_mut(&id) {
                Some(stored) => {
                    *stored = rule;
                    StatusCode::OK
                }
                None => StatusCode::NOT_FOUND,
            }
        }
        async fn remove(State(doorbell): State<Doorbell>, Path(id): Path<i64>) -> StatusCode {
            match doorbell.lock().unwrap().rules.remove(&id) {
                Some(_) => StatusCode::NO_CONTENT,
                None => StatusCode::NOT_FOUND,
            }
        }

        let doorbell: Doorbell = Arc::default();
        let app = Router::new()
            .route("/api/rules", post(create))
            .route("/api/rules/{id}", put(update).delete(remove))
            .with_state(doorbell.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, doorbell)
    }

    /// Rule names and start dates, sorted by name.
    fn rulesOf(doorbell: &Doorbell) -> Vec<(String, String)> {
        let mut rules: Vec<(String, String)> =
            doorbell.lock().unwrap().rules.values().map(|rule| (rule.name.clone(), rule.startDate.clone())).collect();
        rules.sort();
        rules
    }

    fn rule(name: &str, startDate: &str) -> (String, String) {
        (name.to_string(), startDate.to_string())
    }

    fn localTime(month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        let naive = NaiveDate::from_ymd_opt(2026, month, day).unwrap().and_hms_opt(hour, minute, 0).unwrap();
        Local.from_local_datetime(&naive).earliest().unwrap()
    }

    /// The "amazon-mail" entry of the config.
    fn amazonCrawler() -> RegexCrawler {
        let cfg = CrawlerConfig {
            namePrefix: Some("Amazon".to_string()),
            receiver: Some("Patrick - Musterstadt".to_string()),
            deliveryIdentifier: r"Bestellnr\.(?:\s|<[^>]*>|\p{Cf})*([0-9]{3}-[0-9]{7}-[0-9]{7})".to_string(),
            deliveryDateToday: vec!["Zustellung heute {Time} - {Time}".to_string()],
            deliveryDateRelativeDay: vec!["Ankunft {RelativeDay}".to_string()],
            deliveryDateFuture: vec!["Ankunft {Weekday}".to_string(), "Zustellung: {Weekday}".to_string()],
            deliveredMarker: Some(r"\bzugestellt\b".to_string()),
            productLine: Some(r"(?m)^\* (.+)$".to_string()),
            quantityLine: Some(r"Menge: (\d+)".to_string()),
            deleteOrderDeliveredMails: true,
            ..CrawlerConfig::default()
        };
        let rules = WindowRules {
            tolerance: Duration::minutes(120),
            fullDayStartHour: 8,
            fullDayEndHour: 20,
        };
        RegexCrawler::new("amazon-mail", &cfg, rules).unwrap()
    }

    /// Crawls one mail and hands its blocks to the reconciler, as the poll service does. Returns
    /// whether the doorbell took every change, and what the mail came to.
    async fn processMail(reconciler: &Reconciler, crawler: &RegexCrawler, plainText: &str, sentAt: DateTime<Local>) -> ItemOutcome {
        let item = CrawlItem {
            itemId: "<test@amazon.de>".to_string(),
            sequence: None,
            description: "test mail".to_string(),
            title: "test mail".to_string(),
            sender: "test@amazon.de".to_string(),
            sentAt,
            rawText: String::new(),
            decodedTexts: vec![plainText.to_string()],
            plainText: Some(plainText.replace('\n', "\r\n")),
        };
        let origin = AnnouncementOrigin {
            sourceName: "mail",
            crawlerName: crawler.name(),
            namePrefix: crawler.namePrefix(),
            itemDescription: &item.description,
            itemTitle: &item.title,
            itemSender: &item.sender,
            sentAt,
        };
        reconciler.handleAnnouncements(&origin, &crawler.findAnnouncements(&item), sentAt).await
    }

    fn reconcilerFor(baseUrl: String, store: AnnouncementStore) -> Reconciler {
        let (logTx, mut logRx) = mpsc::channel::<LogEvent>(16);
        tokio::spawn(async move { while logRx.recv().await.is_some() {} });
        let client = Arc::new(RuleApiClient::new(&DoorbellConfig {
            baseUrl,
            apiToken: "test".to_string(),
        }));
        let ruleCreation = RuleCreationConfig {
            namePrefix: String::new(),
            autoAck: true,
            singleShot: false,
            deleteAtEnd: true,
        };
        let notifier = Arc::new(Notifier::withoutSinks(logTx.clone()));
        Reconciler::new(store, client, ruleCreation, notifier, logTx)
    }

    #[tokio::test]
    async fn aMailIsOnlySettledIfTheDoorbellTookEverything() {
        let order = include_str!("../crawlers/testdata/amazon-order-confirmation-2026-11-23.txt");
        let crawler = amazonCrawler();

        // Nothing listens on port 1: every rule fails, the packages are stored without one.
        let store = AnnouncementStore::withConnection(Connection::open_in_memory().unwrap());
        let unreachable = reconcilerFor("http://127.0.0.1:1".to_string(), store.clone());
        assert!(!processMail(&unreachable, &crawler, order, localTime(11, 23, 8, 55)).await.settled);
        assert_eq!(store.get(ORDER, 1).unwrap().ruleId, None);

        // The same mail read again with the doorbell back: the rules are created, the mail is settled.
        let (url, doorbell) = startFakeDoorbell().await;
        let reachable = reconcilerFor(url, store.clone());
        assert!(processMail(&reachable, &crawler, order, localTime(11, 23, 8, 55)).await.settled);
        assert_eq!(rulesOf(&doorbell).len(), 4);
        // Nothing to do at all is settled as well.
        assert!(processMail(&reachable, &crawler, order, localTime(11, 23, 8, 55)).await.settled);
    }

    #[tokio::test]
    async fn amazonOrderGetsOneRulePerPackageUntilDelivered() {
        let (url, doorbell) = startFakeDoorbell().await;
        let store = AnnouncementStore::withConnection(Connection::open_in_memory().unwrap());
        let reconciler = reconcilerFor(url, store.clone());
        let crawler = amazonCrawler();

        // Order confirmation, Monday 23 Nov: three packages of this order, one of another.
        let order = include_str!("../crawlers/testdata/amazon-order-confirmation-2026-11-23.txt");
        processMail(&reconciler, &crawler, order, localTime(11, 23, 8, 55)).await;
        assert_eq!(
            rulesOf(&doorbell),
            vec![
                rule("Amazon 302-1111111-1111111 (1)", "2026-11-28"),
                rule("Amazon 302-1111111-1111111 (2)", "2026-11-27"),
                rule("Amazon 302-1111111-1111111 (3)", "2026-11-25"),
                rule("Amazon 302-2222222-2222222", "2026-11-27"),
            ]
        );

        // Wednesday passes without a delivery report: package 3 is late, not done.
        reconciler.closePassedDeliveries(localTime(11, 25, 21, 0)).await;
        assert_eq!(store.get(ORDER, 3).unwrap().state, AnnouncementState::Expired);

        // "In Zustellung", Thursday: three of the four Friday products come today.
        let inDelivery = include_str!("../crawlers/testdata/amazon-in-delivery-2026-11-26.txt");
        processMail(&reconciler, &crawler, inDelivery, localTime(11, 26, 11, 21)).await;
        let rules = rulesOf(&doorbell);
        assert!(rules.contains(&rule("Amazon 302-1111111-1111111 (2)", "2026-11-26")), "{:?}", rules);
        assert!(rules.contains(&rule("Amazon 302-1111111-1111111 (4)", "2026-11-27")), "{:?}", rules);

        // "Zugestellt", Thursday afternoon: package 2 is complete and its rule deleted.
        let delivered = include_str!("../crawlers/testdata/amazon-delivered-2026-11-26.txt");
        processMail(&reconciler, &crawler, delivered, localTime(11, 26, 17, 26)).await;
        assert_eq!(
            rulesOf(&doorbell),
            vec![
                rule("Amazon 302-1111111-1111111 (1)", "2026-11-28"),
                // Still in the fake service; the real one deletes it at the end of its window.
                rule("Amazon 302-1111111-1111111 (3)", "2026-11-25"),
                rule("Amazon 302-1111111-1111111 (4)", "2026-11-27"),
                rule("Amazon 302-2222222-2222222", "2026-11-27"),
            ]
        );
        let package2 = store.get(ORDER, 2).unwrap();
        assert_eq!(package2.state, AnnouncementState::Delivered);
        assert_eq!(package2.ruleId, None);

        // The mails of the day read again after an update: nothing moves.
        let before = rulesOf(&doorbell);
        processMail(&reconciler, &crawler, inDelivery, localTime(11, 26, 11, 21)).await;
        processMail(&reconciler, &crawler, delivered, localTime(11, 26, 17, 26)).await;
        assert_eq!(rulesOf(&doorbell), before);
    }

    #[tokio::test]
    async fn everyMailSaysWhatItCameTo() {
        let (url, _doorbell) = startFakeDoorbell().await;
        let store = AnnouncementStore::withConnection(Connection::open_in_memory().unwrap());
        let reconciler = reconcilerFor(url, store.clone());
        let crawler = amazonCrawler();
        let order = "302-5555555-5555555";
        let inDelivery = include_str!("../crawlers/testdata/amazon-in-delivery-hours-2026-12-21.txt");

        // "Zustellung heute 12h - 16h", the package not known yet.
        let first = processMail(&reconciler, &crawler, inDelivery, localTime(12, 21, 11, 4)).await;
        assert!(first.settled);
        assert_eq!(first.results, vec![format!("{}: rule created, 2026-12-21 10:00-18:00", order)]);

        // A later mail of the day narrows the window.
        let later = inDelivery.replace("Zustellung heute 12h - 16h", "Zustellung heute 14:00 - 15:00");
        let moved = processMail(&reconciler, &crawler, &later, localTime(12, 21, 13, 0)).await;
        assert_eq!(moved.results, vec![format!("{}: window updated, 2026-12-21 12:00-17:00", order)]);

        // Read again: nothing to do.
        let again = processMail(&reconciler, &crawler, &later, localTime(12, 21, 13, 0)).await;
        assert_eq!(again.results, vec![format!("{}: unchanged", order)]);

        // An announcement the crawler cannot read.
        let unreadable = inDelivery.replace("Zustellung heute 12h - 16h", "Zustellung bald");
        let unknown = processMail(&reconciler, &crawler, &unreadable, localTime(12, 21, 13, 30)).await;
        assert_eq!(unknown.results, vec![format!("{}: no delivery window found", order)]);
    }
}
