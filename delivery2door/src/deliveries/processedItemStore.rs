use crate::common::APP_PATHS;

use chrono::{DateTime, Local, TimeZone, Utc};
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tracing::{error, info};

// Table and column names, used to build the SQL statements below.
const ITEMS_TABLE: &str = "processedItems";
const ITEM_ID_COL: &str = "itemId";
const SOURCE_COL: &str = "sourceName";
const SEQUENCE_COL: &str = "sequence";
const DESCRIPTION_COL: &str = "description";
const PROCESSED_AT_COL: &str = "processedAt";
const DELIVERY_IDS_COL: &str = "deliveryIds";
const RESULT_COL: &str = "result";

const STATE_TABLE: &str = "sourceState";
const GENERATION_COL: &str = "generation";
const HIGHEST_SEQUENCE_COL: &str = "highestSequence";

const INFO_TABLE: &str = "storeInfo";
const KEY_COL: &str = "key";
const VALUE_COL: &str = "value";
/// Key of the build that crawled the stored items, see `forgetRecentAfterNewBuild`.
const CRAWLER_BUILD_KEY: &str = "crawlerBuild";

// Separator of the delivery ids of one item. Delivery ids are alphanumeric, so this cannot clash.
const DELIVERY_ID_SEPARATOR: &str = ",";

/// Where a source got to in its own numbering.
///
/// `generation` guards the sequence numbers: an IMAP mailbox reports a `UIDVALIDITY`, and if that
/// changes the UIDs were reused for other mails, which makes every remembered number meaningless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourcePosition {
    pub generation: u32,
    pub highestSequence: u32,
}

/// One item that has already been looked at, as shown in the web UI.
#[derive(Debug, Clone)]
pub struct ProcessedItem {
    pub itemId: String,
    pub sourceName: String,
    pub sequence: Option<u32>,
    pub description: String,
    pub processedAt: DateTime<Local>,
    pub deliveryIds: Vec<String>,
    /// What processing the item came to, e.g. "302-1111111-1111111 (2): window updated, ..." or
    /// "nothing found". Empty for items processed before the column existed.
    pub result: String,
}

/// What `forgetRecentAfterNewBuild` made the sources read again.
#[derive(Debug, PartialEq, Eq)]
pub struct Recrawl {
    /// The build that crawled before, `None` on the first start with this mechanism.
    pub previousBuild: Option<String>,
    pub forgottenItems: usize,
    /// Sources whose position was dropped, sorted.
    pub sources: Vec<String>,
}

struct StoreInner {
    connection: Connection,
    // Ids of all processed items, so the check whether an item is new needs no query.
    knownIds: HashSet<String>,
    positions: HashMap<String, SourcePosition>,
}

/// Remembers which items a source has already delivered, so none of them is ever fetched or parsed
/// twice.
///
/// This is what keeps the traffic on the mail account down: without it every poll cycle would
/// download the whole folder again, including all the mail that has nothing to do with deliveries.
/// Two mechanisms, because neither is sufficient on its own:
///
/// * `SourcePosition` lets the source ask its server for new items only - nothing else is even
///   transferred. Useless after a generation change, and blind to an item that appears with an
///   already-seen number (a mail moved into the folder).
/// * `knownIds` catches exactly those cases, at the price of one cheap identity request per
///   candidate.
///
/// Built like the doorbell server's `RuleStore`: SQLite for durability with the whole state in
/// memory behind one mutex that guards both, and cheaply cloneable so the poll service and the HTTP
/// handlers share it.
#[derive(Clone)]
pub struct ProcessedItemStore {
    inner: Arc<Mutex<StoreInner>>,
}

impl ProcessedItemStore {
    pub fn new() -> Self {
        let connection = Connection::open(&APP_PATHS.deliveryDbFile).unwrap_or_else(|e| {
            error!("Failed to open delivery database {}: {}", APP_PATHS.deliveryDbFile.display(), e);
            std::process::exit(1);
        });
        Self::withConnection(connection)
    }

    fn withConnection(connection: Connection) -> Self {
        Self::initSchema(&connection);

        let knownIds = Self::loadKnownIds(&connection);
        let positions = Self::loadPositions(&connection);
        info!(
            "Loaded {} processed item(s) and {} source position(s) from {}",
            knownIds.len(),
            positions.len(),
            APP_PATHS.deliveryDbFile.display()
        );

        ProcessedItemStore {
            inner: Arc::new(Mutex::new(StoreInner {
                connection,
                knownIds,
                positions,
            })),
        }
    }

    fn initSchema(connection: &Connection) {
        let schema = format!(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS {ITEMS_TABLE} (
                 {ITEM_ID_COL}      TEXT PRIMARY KEY,
                 {SOURCE_COL}       TEXT NOT NULL,
                 {SEQUENCE_COL}     INTEGER,
                 {DESCRIPTION_COL}  TEXT NOT NULL,
                 {PROCESSED_AT_COL} INTEGER NOT NULL,
                 {DELIVERY_IDS_COL} TEXT NOT NULL,
                 {RESULT_COL}       TEXT NOT NULL DEFAULT ''
             );
             CREATE INDEX IF NOT EXISTS idx_{ITEMS_TABLE}_{PROCESSED_AT_COL}
                 ON {ITEMS_TABLE}({PROCESSED_AT_COL});
             CREATE TABLE IF NOT EXISTS {STATE_TABLE} (
                 {SOURCE_COL}           TEXT PRIMARY KEY,
                 {GENERATION_COL}       INTEGER NOT NULL,
                 {HIGHEST_SEQUENCE_COL} INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS {INFO_TABLE} (
                 {KEY_COL}   TEXT PRIMARY KEY,
                 {VALUE_COL} TEXT NOT NULL
             );"
        );
        connection.execute_batch(&schema).unwrap_or_else(|e| {
            error!("Failed to initialize the delivery schema: {}", e);
            std::process::exit(1);
        });
        Self::addResultColumn(connection);
    }

    /// A table of an older build lacks the processing result. Its items keep an empty one.
    fn addResultColumn(connection: &Connection) {
        let hasResult = format!("SELECT COUNT(*) FROM pragma_table_info('{ITEMS_TABLE}') WHERE name = '{RESULT_COL}'");
        let count: i64 = connection.query_row(&hasResult, [], |row| row.get(0)).unwrap_or(0);
        if count > 0 {
            return;
        }
        let alter = format!("ALTER TABLE {ITEMS_TABLE} ADD COLUMN {RESULT_COL} TEXT NOT NULL DEFAULT ''");
        connection.execute_batch(&alter).unwrap_or_else(|e| {
            error!("Failed to add the column {} to {}: {}", RESULT_COL, ITEMS_TABLE, e);
            std::process::exit(1);
        });
        info!("Added the column {} to {}", RESULT_COL, ITEMS_TABLE);
    }

    // --------------------------- Reads (in-memory) ---------------------------

    /// Whether the item has already been processed, i.e. must not be fetched or parsed again.
    pub fn isKnown(&self, itemId: &str) -> bool {
        self.inner.lock().unwrap().knownIds.contains(itemId)
    }

    /// How far the source got last time, or None if it has never run (or was reset for a re-scan).
    pub fn position(&self, sourceName: &str) -> Option<SourcePosition> {
        self.inner.lock().unwrap().positions.get(sourceName).copied()
    }

    // --------------------------- Reads (database) ---------------------------

    /// All processed items, newest first, for the web UI - the retention keeps them to the last 30
    /// days. Read from the database because only the ids are kept in memory - the details are only
    /// needed by the UI.
    pub fn allItems(&self) -> Vec<ProcessedItem> {
        let sql = format!(
            "SELECT {ITEM_ID_COL}, {SOURCE_COL}, {SEQUENCE_COL}, {DESCRIPTION_COL}, {PROCESSED_AT_COL}, {DELIVERY_IDS_COL}, {RESULT_COL} \
             FROM {ITEMS_TABLE} ORDER BY {PROCESSED_AT_COL} DESC, {SEQUENCE_COL} DESC"
        );
        let inner = self.inner.lock().unwrap();
        let mut stmt = match inner.connection.prepare(&sql) {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to prepare the processed items query: {}", e);
                return Vec::new();
            }
        };
        let rows = stmt.query_map([], |row| {
            let processedAt: i64 = row.get(4)?;
            let deliveryIds: String = row.get(5)?;
            Ok(ProcessedItem {
                itemId: row.get(0)?,
                sourceName: row.get(1)?,
                sequence: row.get(2)?,
                description: row.get(3)?,
                processedAt: Utc.timestamp_opt(processedAt, 0).single().unwrap_or_else(Utc::now).with_timezone(&Local),
                deliveryIds: splitDeliveryIds(&deliveryIds),
                result: row.get(6)?,
            })
        });
        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(e) => {
                error!("Failed to query the processed items: {}", e);
                Vec::new()
            }
        }
    }

    /// How many items of a source have been processed, for the web UI.
    pub fn countForSource(&self, sourceName: &str) -> u32 {
        let sql = format!("SELECT COUNT(*) FROM {ITEMS_TABLE} WHERE {SOURCE_COL} = ?1");
        let inner = self.inner.lock().unwrap();
        inner.connection.query_row(&sql, rusqlite::params![sourceName], |row| row.get(0)).unwrap_or(0)
    }

    // --------------------------- Writes ---------------------------
    // The in-memory state is only updated once the database write succeeded, so an item counts as
    // processed exactly when it is durably recorded. On a crash in between it is fetched again, which
    // is the harmless direction.

    /// Records an item as processed, together with the delivery ids it yielded (empty for the mail
    /// that has nothing to do with a delivery - that one has to be paid for exactly once, too).
    pub fn recordProcessed(&self, item: &ProcessedItem) {
        let sql = format!(
            "INSERT OR REPLACE INTO {ITEMS_TABLE} \
             ({ITEM_ID_COL}, {SOURCE_COL}, {SEQUENCE_COL}, {DESCRIPTION_COL}, {PROCESSED_AT_COL}, {DELIVERY_IDS_COL}, {RESULT_COL}) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
        );
        let mut inner = self.inner.lock().unwrap();
        let result = inner.connection.execute(
            &sql,
            rusqlite::params![
                item.itemId,
                item.sourceName,
                item.sequence,
                item.description,
                item.processedAt.timestamp(),
                item.deliveryIds.join(DELIVERY_ID_SEPARATOR),
                item.result,
            ],
        );
        match result {
            Ok(_) => {
                inner.knownIds.insert(item.itemId.clone());
            }
            Err(e) => error!("Failed to record processed item {}: {}", item.itemId, e),
        }
    }

    /// Stores how far the source got. Only called after the items up to `highestSequence` have been
    /// recorded, so a crash can never skip one.
    pub fn setPosition(&self, sourceName: &str, position: SourcePosition) {
        let sql = format!(
            "INSERT OR REPLACE INTO {STATE_TABLE} ({SOURCE_COL}, {GENERATION_COL}, {HIGHEST_SEQUENCE_COL}) \
             VALUES (?1, ?2, ?3)"
        );
        let mut inner = self.inner.lock().unwrap();
        let result = inner.connection.execute(&sql, rusqlite::params![sourceName, position.generation, position.highestSequence]);
        match result {
            Ok(_) => {
                inner.positions.insert(sourceName.to_string(), position);
            }
            Err(e) => error!("Failed to store the position of source {}: {}", sourceName, e),
        }
    }

    /// Drops the items processed before `cutoff`. Returns how many went.
    ///
    /// The caller has to keep `cutoff` before the source's `lookBackDays`: an item that is forgotten
    /// but still searched would be downloaded and processed again.
    pub fn deleteProcessedBefore(&self, cutoff: DateTime<Local>) -> usize {
        let sql = format!("DELETE FROM {ITEMS_TABLE} WHERE {PROCESSED_AT_COL} < ?1");
        let mut inner = self.inner.lock().unwrap();
        match inner.connection.execute(&sql, rusqlite::params![cutoff.timestamp()]) {
            Ok(0) => 0,
            Ok(count) => {
                inner.knownIds = Self::loadKnownIds(&inner.connection);
                count
            }
            Err(e) => {
                error!("Failed to delete old processed items: {}", e);
                0
            }
        }
    }

    /// Forgets everything about a source, so its next poll reads it from scratch. The handle behind
    /// the "re-scan" button of the web UI.
    pub fn forgetSource(&self, sourceName: &str) {
        let mut inner = self.inner.lock().unwrap();
        let deleteItems = format!("DELETE FROM {ITEMS_TABLE} WHERE {SOURCE_COL} = ?1");
        let deleteState = format!("DELETE FROM {STATE_TABLE} WHERE {SOURCE_COL} = ?1");
        for sql in [deleteItems, deleteState] {
            if let Err(e) = inner.connection.execute(&sql, rusqlite::params![sourceName]) {
                error!("Failed to forget source {}: {}", sourceName, e);
                return;
            }
        }
        inner.positions.remove(sourceName);
        // The ids of the other sources stay, so the whole set has to be rebuilt from the database.
        inner.knownIds = Self::loadKnownIds(&inner.connection);
        info!("Forgot all processed items of source {}", sourceName);
    }

    /// Makes the sources read the recent items again if they were crawled by another build.
    ///
    /// A new build - or a new config, `build` names both - may find what the old one missed: a
    /// pattern was fixed, a crawler added. Items are otherwise processed exactly once, forever, so
    /// without this a mail of today that the old build overlooked would stay overlooked.
    ///
    /// Everything processed since `since` (the start of today) is forgotten, and so is the position of
    /// every source it came from: the UID watermark would skip those mails on the server already. The
    /// next poll then asks for the whole `lookBackDays` again, but only downloads the forgotten ones -
    /// the others are still known by their Message-ID.
    ///
    /// Reading a mail again is harmless: the reconciler ignores a delivery that is unchanged or done.
    ///
    /// Returns `None` if `build` is the one that crawled last, i.e. nothing changed.
    pub fn forgetRecentAfterNewBuild(&self, build: &str, since: DateTime<Local>) -> Option<Recrawl> {
        let mut inner = self.inner.lock().unwrap();
        let previousBuild = Self::loadInfo(&inner.connection, CRAWLER_BUILD_KEY);
        if previousBuild.as_deref() == Some(build) {
            return None;
        }

        let selectSources = format!("SELECT DISTINCT {SOURCE_COL} FROM {ITEMS_TABLE} WHERE {PROCESSED_AT_COL} >= ?1 ORDER BY {SOURCE_COL}");
        let deleteItems = format!("DELETE FROM {ITEMS_TABLE} WHERE {PROCESSED_AT_COL} >= ?1");
        let deleteState = format!("DELETE FROM {STATE_TABLE} WHERE {SOURCE_COL} = ?1");
        let storeBuild = format!("INSERT OR REPLACE INTO {INFO_TABLE} ({KEY_COL}, {VALUE_COL}) VALUES (?1, ?2)");

        // One transaction: forgetting the items without their positions would not read them again,
        // and storing the build without forgetting would never read them again.
        let result = (|| -> rusqlite::Result<(Vec<String>, usize)> {
            let tx = inner.connection.unchecked_transaction()?;
            let sources: Vec<String> = {
                let mut stmt = tx.prepare(&selectSources)?;
                stmt.query_map(rusqlite::params![since.timestamp()], |row| row.get(0))?.collect::<Result<_, _>>()?
            };
            let forgottenItems = tx.execute(&deleteItems, rusqlite::params![since.timestamp()])?;
            for source in &sources {
                tx.execute(&deleteState, rusqlite::params![source])?;
            }
            tx.execute(&storeBuild, rusqlite::params![CRAWLER_BUILD_KEY, build])?;
            tx.commit()?;
            Ok((sources, forgottenItems))
        })();

        let (sources, forgottenItems) = match result {
            Ok(result) => result,
            Err(e) => {
                error!("Failed to forget the items processed by the previous build: {}", e);
                return None;
            }
        };
        for source in &sources {
            inner.positions.remove(source);
        }
        inner.knownIds = Self::loadKnownIds(&inner.connection);
        info!(
            "Build changed ({} -> {}): {} item(s) processed since {} will be read again",
            previousBuild.as_deref().unwrap_or("unknown"),
            build,
            forgottenItems,
            since.format("%Y-%m-%d %H:%M")
        );
        Some(Recrawl {
            previousBuild,
            forgottenItems,
            sources,
        })
    }

    // --------------------------- Loading ---------------------------

    fn loadInfo(connection: &Connection, key: &str) -> Option<String> {
        let sql = format!("SELECT {VALUE_COL} FROM {INFO_TABLE} WHERE {KEY_COL} = ?1");
        connection.query_row(&sql, rusqlite::params![key], |row| row.get(0)).ok()
    }

    fn loadKnownIds(connection: &Connection) -> HashSet<String> {
        let sql = format!("SELECT {ITEM_ID_COL} FROM {ITEMS_TABLE}");
        let mut stmt = match connection.prepare(&sql) {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to prepare the processed item query: {}", e);
                return HashSet::new();
            }
        };
        match stmt.query_map([], |row| row.get::<_, String>(0)) {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(e) => {
                error!("Failed to load the processed items: {}", e);
                HashSet::new()
            }
        }
    }

    fn loadPositions(connection: &Connection) -> HashMap<String, SourcePosition> {
        let sql = format!("SELECT {SOURCE_COL}, {GENERATION_COL}, {HIGHEST_SEQUENCE_COL} FROM {STATE_TABLE}");
        let mut stmt = match connection.prepare(&sql) {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to prepare the source state query: {}", e);
                return HashMap::new();
            }
        };
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                SourcePosition {
                    generation: row.get(1)?,
                    highestSequence: row.get(2)?,
                },
            ))
        });
        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(e) => {
                error!("Failed to load the source states: {}", e);
                HashMap::new()
            }
        }
    }
}

fn splitDeliveryIds(stored: &str) -> Vec<String> {
    if stored.is_empty() {
        return Vec::new();
    }
    stored.split(DELIVERY_ID_SEPARATOR).map(|id| id.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, NaiveDate};

    fn localTime(day: u32, hour: u32) -> DateTime<Local> {
        let naive = NaiveDate::from_ymd_opt(2026, 12, day).unwrap().and_hms_opt(hour, 0, 0).unwrap();
        Local.from_local_datetime(&naive).earliest().unwrap()
    }

    #[test]
    fn itemsProcessedBeforeTheCutoffAreForgotten() {
        let store = storeCrawledBy(
            "build",
            &[("<old@x>", "mail", 1, localTime(1, 9)), ("<new@x>", "mail", 2, localTime(20, 9))],
        );
        assert_eq!(store.deleteProcessedBefore(localTime(10, 0)), 1);
        assert!(!store.isKnown("<old@x>"));
        assert!(store.isKnown("<new@x>"));
        // The position is kept: the source still knows where it got to.
        assert_eq!(store.position("mail").map(|p| p.highestSequence), Some(2));
    }

    /// A store in which `build` processed the items, each of them raising its source's position.
    fn storeCrawledBy(build: &str, items: &[(&str, &str, u32, DateTime<Local>)]) -> ProcessedItemStore {
        let store = ProcessedItemStore::withConnection(Connection::open_in_memory().unwrap());
        // On the empty store this only registers the build.
        store.forgetRecentAfterNewBuild(build, localTime(1, 0));
        for (itemId, sourceName, sequence, processedAt) in items {
            store.recordProcessed(&ProcessedItem {
                itemId: itemId.to_string(),
                sourceName: sourceName.to_string(),
                sequence: Some(*sequence),
                description: String::new(),
                processedAt: *processedAt,
                deliveryIds: Vec::new(),
                result: String::new(),
            });
            let position = SourcePosition {
                generation: 1,
                highestSequence: *sequence,
            };
            store.setPosition(sourceName, position);
        }
        store
    }

    #[test]
    fn newBuildForgetsTodaysItemsAndTheirSourcePositions() {
        let today = localTime(7, 0);
        let store = storeCrawledBy(
            "build 1",
            &[
                ("<yesterday@a>", "mailA", 1, today - Duration::hours(2)),
                ("<today@a>", "mailA", 2, localTime(7, 9)),
                ("<yesterday@b>", "mailB", 5, today - Duration::hours(1)),
            ],
        );

        let recrawl = store.forgetRecentAfterNewBuild("build 2", today).expect("a new build has to re-crawl");
        assert_eq!(recrawl.previousBuild.as_deref(), Some("build 1"));
        assert_eq!(recrawl.forgottenItems, 1);
        assert_eq!(recrawl.sources, vec!["mailA".to_string()]);

        assert!(!store.isKnown("<today@a>"));
        assert!(store.isKnown("<yesterday@a>"));
        assert!(store.isKnown("<yesterday@b>"));
        // Without dropping the watermark the server would not even offer today's mail again.
        assert_eq!(store.position("mailA"), None);
        assert_eq!(
            store.position("mailB"),
            Some(SourcePosition {
                generation: 1,
                highestSequence: 5
            })
        );

        // The next start of build 2 is a plain restart.
        assert_eq!(store.forgetRecentAfterNewBuild("build 2", today), None);
    }

    #[test]
    fn sameBuildForgetsNothing() {
        let today = localTime(7, 0);
        let store = storeCrawledBy("build 1", &[("<today@a>", "mailA", 2, localTime(7, 9))]);
        assert_eq!(store.forgetRecentAfterNewBuild("build 1", today), None);
        assert!(store.isKnown("<today@a>"));
        assert!(store.position("mailA").is_some());
    }

    #[test]
    fn unknownPreviousBuildCountsAsAnotherOne() {
        // The first start with this mechanism: the database has items, but no build yet.
        let store = ProcessedItemStore::withConnection(Connection::open_in_memory().unwrap());
        store.recordProcessed(&ProcessedItem {
            itemId: "<today@a>".to_string(),
            sourceName: "mailA".to_string(),
            sequence: Some(2),
            description: String::new(),
            processedAt: localTime(7, 9),
            deliveryIds: Vec::new(),
            result: String::new(),
        });
        let recrawl = store.forgetRecentAfterNewBuild("build 1", localTime(7, 0)).expect("has to re-crawl");
        assert_eq!(recrawl.previousBuild, None);
        assert!(!store.isKnown("<today@a>"));
    }

    #[test]
    fn olderTableGetsTheResultColumn() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE processedItems (
                     itemId TEXT PRIMARY KEY, sourceName TEXT NOT NULL, sequence INTEGER,
                     description TEXT NOT NULL, processedAt INTEGER NOT NULL, deliveryIds TEXT NOT NULL);
                 INSERT INTO processedItems VALUES ('<old@example.de>', 'mail', 1, 'old mail', 0, '');",
            )
            .unwrap();
        let store = ProcessedItemStore::withConnection(connection);
        assert!(store.isKnown("<old@example.de>"));
        store.recordProcessed(&ProcessedItem {
            itemId: "<new@example.de>".to_string(),
            sourceName: "mail".to_string(),
            sequence: Some(2),
            description: "new mail".to_string(),
            processedAt: Local::now(),
            deliveryIds: Vec::new(),
            result: "nothing found".to_string(),
        });
        let results: Vec<String> = store.allItems().into_iter().map(|item| item.result).collect();
        assert_eq!(results, vec!["nothing found".to_string(), String::new()]);
    }
}
