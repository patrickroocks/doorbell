use crate::common::CrawlItem;
use crate::configStore::ConfigStore;
use crate::crawlers::crawler::Crawler;
use crate::crawlers::createCrawler;
use crate::crawlers::deliveryWindow::WindowRules;
use crate::deliveries::processedItemStore::{ProcessedItem, ProcessedItemStore, SourcePosition};
use crate::deliveries::reconciler::{AnnouncementOrigin, SharedReconciler};
use crate::logger::eventTypes::{LogEvent, LogEventType};
use crate::sources::createSource;
use crate::sources::source::{FetchedItems, Source};
use crate::util::notifyWithState::NotifyWithState;

use chrono::{DateTime, Duration as ChronoDuration, Local};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tracing::{debug, error, info};

/// How long deliveries and processed mails are kept in the database. The service log has its own
/// retention, `logRetentionDays`.
const RETENTION_DAYS: u32 = 30;

/// When the poll service last ran and when it runs next, shared with the HTTP layer - which can
/// also ask for a poll right now.
///
/// The times are read-only for everybody but the poll service itself. Cheaply cloneable.
#[derive(Clone)]
pub struct PollStatus {
    inner: Arc<Mutex<PollTimes>>,
    pollNow: Arc<Notify>,
}

#[derive(Default)]
struct PollTimes {
    lastPoll: Option<DateTime<Local>>,
    nextPoll: Option<DateTime<Local>>,
}

impl PollStatus {
    pub fn new() -> Self {
        PollStatus {
            inner: Arc::new(Mutex::new(PollTimes::default())),
            pollNow: Arc::new(Notify::new()),
        }
    }

    /// Asks the poll service for a poll cycle now instead of at the next interval.
    ///
    /// A request during a running cycle is kept and starts one more cycle right after it, so a mail
    /// that arrived meanwhile is not left waiting a whole interval. Several requests collapse into one.
    pub fn requestPollNow(&self) {
        self.pollNow.notify_one();
    }

    async fn pollNowRequested(&self) {
        self.pollNow.notified().await;
    }

    pub fn lastPoll(&self) -> Option<DateTime<Local>> {
        self.inner.lock().unwrap().lastPoll
    }

    pub fn nextPoll(&self) -> Option<DateTime<Local>> {
        self.inner.lock().unwrap().nextPoll
    }

    fn record(&self, finished: DateTime<Local>, interval: Duration) {
        let mut inner = self.inner.lock().unwrap();
        inner.lastPoll = Some(finished);
        inner.nextPoll = ChronoDuration::from_std(interval).ok().map(|delay| finished + delay);
    }
}

/*
PollService implementation
--------------------------

The single worker of the service: queries every configured source, hands the fetched items to the
source's crawler and reports the delivery ids that were found. The first query runs at startup, the
following ones every `queryIntervalSeconds`.

Findings are remembered per (item, delivery id), so a mail that stays in the folder is only reported
once and the hourly log stays short. The memory is not persisted - after a restart everything is new
again, which is intended for now.

Arguments:
- cfg: The global config
- logTx: The service log, for mails moved to the trash.
- cancelNotify: Notification for cancellation, so a running service can be shut down between polls.
*/
pub struct PollService {
    sources: Vec<Box<dyn Source>>,
    crawlers: HashMap<String, Box<dyn Crawler>>,
    queryInterval: Duration,
    /// Deliveries and processed items older than this are deleted, see `RETENTION_DAYS`.
    retention: ChronoDuration,
    processedItems: ProcessedItemStore,
    reconciler: SharedReconciler,
    pollStatus: PollStatus,
    logTx: mpsc::Sender<LogEvent>,
    cancelNotify: Arc<NotifyWithState>,
}

impl PollService {
    pub fn new(
        cfg: Arc<ConfigStore>,
        processedItems: ProcessedItemStore,
        reconciler: SharedReconciler,
        pollStatus: PollStatus,
        logTx: mpsc::Sender<LogEvent>,
        cancelNotify: Arc<NotifyWithState>,
    ) -> Self {
        // Crawlers are built once - a broken pattern is a config error and must not be discovered on
        // every poll.
        let windowRules = WindowRules::fromConfig(&cfg.general);
        let mut crawlers: HashMap<String, Box<dyn Crawler>> = HashMap::new();
        for (name, crawlerCfg) in &cfg.crawlers {
            match createCrawler(name, crawlerCfg, windowRules.clone()) {
                Ok(crawler) => {
                    crawlers.insert(name.clone(), crawler);
                }
                Err(e) => ConfigStore::handleError(&format!("Invalid pattern of crawler \"{}\"", name), e),
            }
        }

        let sources: Vec<Box<dyn Source>> = cfg.sources.iter().map(|source| createSource(source, processedItems.clone())).collect();

        // A processed mail must not be forgotten while a source still searches that far back - it
        // would be downloaded and processed again.
        let longestLookBack = cfg.sources.iter().map(|source| source.lookBackDays() + 1).max().unwrap_or(0);
        let retentionDays = RETENTION_DAYS.max(longestLookBack);

        PollService {
            sources,
            crawlers,
            queryInterval: Duration::from_secs(cfg.general.queryIntervalSeconds),
            retention: ChronoDuration::days(retentionDays as i64),
            processedItems,
            reconciler,
            pollStatus,
            logTx,
            cancelNotify,
        }
    }

    pub async fn run(&mut self) {
        let cancelNotify = self.cancelNotify.clone();
        loop {
            // Poll first, wait afterwards - the first query has to happen at startup.
            self.runPollCycle().await;
            tokio::select! {
                _ = cancelNotify.notified() => {
                    info!("PollService: cancellation requested, shutting down...");
                    break;
                }
                _ = tokio::time::sleep(self.queryInterval) => {}
                _ = self.pollStatus.pollNowRequested() => {
                    info!("PollService: poll requested from the web UI");
                }
            }
        }
    }

    /// One query of all sources.
    async fn runPollCycle(&mut self) {
        info!("Poll cycle started ({} source(s))", self.sources.len());
        let mut itemCount = 0usize;
        let mut deliveryCount = 0usize;

        for source in &self.sources {
            let fetched = match source.fetchItems().await {
                Ok(fetched) => fetched,
                Err(e) => {
                    // One unreachable source must not stop the others or the service.
                    error!("{}: {}", source.name(), e);
                    continue;
                }
            };
            let items = &fetched.items;
            if items.is_empty() {
                debug!("{}: nothing new", source.name());
                // Still advance: a cycle in which everything turned out to be known settles those
                // numbers, and skipping this would make the source offer them again forever.
                self.advancePosition(source.name(), &fetched);
                continue;
            }
            info!("{}: {} new item(s)", source.name(), items.len());
            let mut toTrash: Vec<&CrawlItem> = Vec::new();

            for item in items {
                // Every crawler of the source sees every item: one folder can hold the announcements
                // of several carriers, and only the crawler whose identifier matches reports anything.
                let mut deliveryIds: Vec<String> = Vec::new();
                // What the item came to, over all crawlers - the "Processing result" of the web UI.
                let mut results: Vec<String> = Vec::new();
                // Whether the item goes to the trash: only if every crawler that reported something
                // asks for it, and the doorbell took everything it caused. `None` while no crawler
                // has reported anything.
                let mut trashItem: Option<bool> = None;
                for crawlerName in source.crawlerNames() {
                    // Existence of the crawlers is validated when the config is read.
                    let Some(crawler) = self.crawlers.get(crawlerName) else {
                        error!("{}: unknown crawler \"{}\"", source.name(), crawlerName);
                        continue;
                    };

                    let announcements = crawler.findAnnouncements(item);
                    if announcements.is_empty() {
                        continue;
                    }
                    let crawlerTrashes = crawler.trashesAfterProcessing(item, &announcements);
                    for announcement in &announcements {
                        let window = match (&announcement.window, announcement.delivered) {
                            (_, true) => "delivered".to_string(),
                            (Some(window), false) => window.to_string(),
                            (None, false) => "unknown".to_string(),
                        };
                        let products = match announcement.products.len() {
                            0 => String::new(),
                            count => format!(", {} product(s)", count),
                        };
                        info!(
                            "  delivery id {}  (crawler {}, window {}{}, {})",
                            announcement.deliveryId,
                            crawler.name(),
                            window,
                            products,
                            item.description
                        );
                        deliveryCount += 1;
                    }

                    // Create or refine the doorbell rules before the item counts as processed: a crash
                    // in between costs one more download, while the other order could lose an
                    // announcement.
                    let origin = AnnouncementOrigin {
                        sourceName: source.name(),
                        crawlerName: crawler.name(),
                        namePrefix: crawler.namePrefix(),
                        itemDescription: &item.description,
                        itemTitle: &item.title,
                        itemSender: &item.sender,
                        sentAt: item.sentAt,
                    };
                    let outcome = self.reconciler.handleAnnouncements(&origin, &announcements, Local::now()).await;
                    let settled = outcome.settled;
                    results.extend(outcome.results);
                    if crawlerTrashes && !settled {
                        info!("  kept, the doorbell service did not take every change: {}", item.description);
                    }
                    trashItem = Some(trashItem.unwrap_or(true) && crawlerTrashes && settled);
                    // An order split into packages reports its number once per package.
                    for announcement in announcements {
                        if !deliveryIds.contains(&announcement.deliveryId) {
                            deliveryIds.push(announcement.deliveryId);
                        }
                    }
                }

                if deliveryIds.is_empty() {
                    // The rest of the inbox. Not worth a log entry, but it is recorded, so it is
                    // never downloaded again.
                    debug!("  no delivery id in: {}", item.description);
                }
                let result = if results.is_empty() {
                    "nothing found".to_string()
                } else {
                    results.join("; ")
                };
                self.recordProcessed(source.name(), item, deliveryIds, result);
                itemCount += 1;
                if trashItem == Some(true) {
                    toTrash.push(item);
                }
            }

            // After the items are recorded: a mail that is gone can never be processed again, so it
            // has to be settled first.
            self.moveToTrash(source.as_ref(), &toTrash, fetched.generation).await;

            // Only now, with every item of this source durably recorded, the source may skip them
            // next time. A crash in between costs one more download, never a lost mail.
            self.advancePosition(source.name(), &fetched);
        }

        // Deliveries whose window has passed are closed, so their mails can never bring them back.
        self.reconciler.closePassedDeliveries(Local::now()).await;
        self.deleteOldEntries();
        // Everything this cycle did to the rules goes out as one message per sink.
        self.reconciler.sendNotifications(Local::now()).await;

        self.pollStatus.record(Local::now(), self.queryInterval);
        info!(
            "Poll cycle finished: {} new item(s), {} delivery id(s) in them",
            itemCount, deliveryCount
        );
    }

    /// Keeps the database to the recent past: deliveries whose windows ended and mails processed
    /// longer than the retention ago are deleted. The service log is not touched.
    fn deleteOldEntries(&self) {
        let cutoff = Local::now() - self.retention;
        let packages = self.reconciler.forgetEndedBefore(cutoff);
        let items = self.processedItems.deleteProcessedBefore(cutoff);
        if packages > 0 || items > 0 {
            info!(
                "Deleted {} delivery package(s) and {} processed item(s) older than {} days",
                packages,
                items,
                self.retention.num_days()
            );
        }
    }

    /// Moves the processed mails of a source to its trash, as far as their crawlers ask for it. A
    /// failure is logged and nothing else: the mails were processed, they only stay where they are.
    async fn moveToTrash(&self, source: &dyn Source, items: &[&CrawlItem], generation: Option<u32>) {
        if items.is_empty() {
            return;
        }
        match source.moveToTrash(items, generation).await {
            Ok(_) => {
                for item in items {
                    self.logEvent(LogEventType::ItemTrashed, format!("{}: {}", source.name(), item.description)).await;
                }
            }
            Err(e) => {
                error!("{}: {}", source.name(), e);
                self.logEvent(LogEventType::SourceFailed, format!("{}: {}", source.name(), e)).await;
            }
        }
    }

    async fn logEvent(&self, eventType: LogEventType, details: String) {
        self.logTx.send(LogEvent::new(eventType, details)).await.unwrap_or_default();
    }

    /// Remembers an item as processed, so neither its body nor its content is ever fetched again.
    fn recordProcessed(&self, sourceName: &str, item: &CrawlItem, deliveryIds: Vec<String>, result: String) {
        self.processedItems.recordProcessed(&ProcessedItem {
            itemId: item.itemId.clone(),
            sourceName: sourceName.to_string(),
            sequence: item.sequence,
            description: item.description.clone(),
            processedAt: Local::now(),
            deliveryIds,
            result,
        });
    }

    /// Moves the source's high-water mark up to what this cycle settled, so the next poll asks its
    /// server only for what came after it.
    ///
    /// The mark never moves backwards: a cycle in which only an older item was new must not lose that
    /// a newer one is long done. A source without its own numbering reports no generation; it relies
    /// on the item ids alone, so there is no mark to advance.
    fn advancePosition(&self, sourceName: &str, fetched: &FetchedItems) {
        let Some(generation) = fetched.generation else {
            return;
        };
        let Some(settled) = fetched.highestSettledSequence else {
            return;
        };
        // A remembered position of another generation says nothing about these numbers.
        let previous = self.processedItems.position(sourceName).filter(|position| position.generation == generation);
        let highestSequence = match previous {
            Some(position) => settled.max(position.highestSequence),
            None => settled,
        };
        self.processedItems.setPosition(
            sourceName,
            SourcePosition {
                generation,
                highestSequence,
            },
        );
    }
}
