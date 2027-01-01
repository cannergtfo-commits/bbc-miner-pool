//! SQLite persistence for workers, shares, rounds, blocks, balances, and payout batches.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::Path;
use std::sync::Mutex;

/// Pool database.
pub struct Store {
    conn: Mutex<Connection>,
}

/// One immature or payable credit tied to a found block.
#[derive(Clone, Debug)]
pub struct ImmatureBlock {
    /// Block id hex.
    pub block_id: String,
    /// Height.
    pub height: u64,
}

/// A newly accepted pool block and its PPLNS credits.
#[derive(Clone, Debug)]
pub struct FoundBlock<'a> {
    /// Block id hex.
    pub block_id: &'a str,
    /// Height.
    pub height: u64,
    /// Work template id.
    pub template: &'a str,
    /// Winning nonce.
    pub nonce: u64,
    /// Coinbase reward.
    pub reward: u128,
    /// Height at which credits may mature.
    pub mature_at: u64,
    /// Per-miner credits.
    pub credits: &'a [(String, u128)],
}

/// Persisted in-flight payout batch.
#[derive(Clone, Debug)]
pub struct PayoutBatch {
    /// Batch id.
    pub batch_id: u64,
    /// Deterministic txid, once signed.
    pub txid: Option<String>,
    /// Sender nonce.
    pub sender_nonce: u64,
    /// Last height at which the tx may be included.
    pub valid_until: u64,
    /// prepared / signed / broadcasting / pending.
    pub status: String,
    /// Signed tx hex, once available.
    pub signed_tx: Option<String>,
    /// Recipients and amounts.
    pub items: Vec<(String, u128)>,
}

impl Store {
    /// Open or create the database.
    pub fn open(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
            .map_err(|e| e.to_string())?;
        Self::migrate(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn migrate(conn: &Connection) -> Result<(), String> {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS workers (
                address TEXT PRIMARY KEY,
                last_seen INTEGER NOT NULL,
                difficulty INTEGER NOT NULL,
                shares INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS shares (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                address TEXT NOT NULL,
                template TEXT NOT NULL,
                nonce TEXT NOT NULL,
                difficulty INTEGER NOT NULL,
                height INTEGER NOT NULL,
                ts INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS shares_ts ON shares(ts);
            CREATE INDEX IF NOT EXISTS shares_addr_ts ON shares(address, ts);
            CREATE TABLE IF NOT EXISTS blocks (
                block_id TEXT PRIMARY KEY,
                height INTEGER NOT NULL,
                template TEXT NOT NULL,
                nonce TEXT NOT NULL,
                reward TEXT NOT NULL,
                status TEXT NOT NULL
            );
            CREATE UNIQUE INDEX IF NOT EXISTS blocks_canonical_height
                ON blocks(height) WHERE status != 'orphaned';
            CREATE TABLE IF NOT EXISTS balances (
                address TEXT PRIMARY KEY,
                immature TEXT NOT NULL,
                payable TEXT NOT NULL,
                pending_payout TEXT NOT NULL DEFAULT '0',
                paid TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS credits (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                address TEXT NOT NULL,
                height INTEGER NOT NULL,
                block_id TEXT NOT NULL,
                amount TEXT NOT NULL,
                mature_at INTEGER NOT NULL,
                state TEXT NOT NULL,
                UNIQUE(block_id, address)
            );
            CREATE TABLE IF NOT EXISTS payout_batches (
                batch_id INTEGER PRIMARY KEY,
                txid TEXT,
                sender_nonce INTEGER NOT NULL,
                valid_until INTEGER NOT NULL,
                status TEXT NOT NULL,
                signed_tx TEXT,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS payout_batch_items (
                batch_id INTEGER NOT NULL,
                address TEXT NOT NULL,
                amount TEXT NOT NULL,
                PRIMARY KEY (batch_id, address)
            );
            CREATE TABLE IF NOT EXISTS quarantined (
                address TEXT PRIMARY KEY,
                reason TEXT NOT NULL,
                amount TEXT NOT NULL
            );
            ",
        )
        .map_err(|e| e.to_string())?;
        // Old 49c9485 databases used height as the blocks primary key. Recreate if needed.
        let has_block_id: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('blocks') WHERE name='block_id'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_block_id == 0 {
            conn.execute_batch(
                "
                DROP TABLE IF EXISTS blocks;
                CREATE TABLE blocks (
                    block_id TEXT PRIMARY KEY,
                    height INTEGER NOT NULL,
                    template TEXT NOT NULL,
                    nonce TEXT NOT NULL,
                    reward TEXT NOT NULL,
                    status TEXT NOT NULL
                );
                CREATE UNIQUE INDEX blocks_canonical_height
                    ON blocks(height) WHERE status != 'orphaned';
                ",
            )
            .map_err(|e| e.to_string())?;
        }
        let has_pending: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('balances') WHERE name='pending_payout'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_pending == 0 {
            conn.execute(
                "ALTER TABLE balances ADD COLUMN pending_payout TEXT NOT NULL DEFAULT '0'",
                [],
            )
            .map_err(|e| e.to_string())?;
        }
        Self::migrate_credits(conn)?;
        Self::ensure_share_indexes(conn)?;
        Ok(())
    }

    fn table_exists(conn: &Connection, name: &str) -> Result<bool, String> {
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                params![name],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(n > 0)
    }

    fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool, String> {
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name=?2",
                params![table, column],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(n > 0)
    }

    fn ensure_share_indexes(conn: &Connection) -> Result<(), String> {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS shares_ts ON shares(ts);
             CREATE INDEX IF NOT EXISTS shares_addr_ts ON shares(address, ts);",
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Add `credits.block_id` when upgrading a 49c9485 database.
    fn migrate_credits(conn: &Connection) -> Result<(), String> {
        if !Self::table_exists(conn, "credits")? {
            return Ok(());
        }
        if !Self::column_exists(conn, "credits", "block_id")? {
            conn.execute(
                "ALTER TABLE credits ADD COLUMN block_id TEXT NOT NULL DEFAULT ''",
                [],
            )
            .map_err(|e| e.to_string())?;
        }
        // Prefer a recorded canonical block id at the same height when one exists.
        conn.execute(
            "UPDATE credits SET block_id = (
                 SELECT b.block_id FROM blocks b
                 WHERE b.height = credits.height AND b.status != 'orphaned'
                 LIMIT 1
             )
             WHERE block_id = ''
               AND EXISTS (
                 SELECT 1 FROM blocks b
                 WHERE b.height = credits.height AND b.status != 'orphaned'
               )",
            [],
        )
        .map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE credits SET block_id = 'legacy-' || height WHERE block_id = ''",
            [],
        )
        .map_err(|e| e.to_string())?;
        // Old schemas allowed duplicate (height, address) credits after a same-height reorg.
        conn.execute(
            "DELETE FROM credits WHERE id NOT IN (
                 SELECT MIN(id) FROM credits GROUP BY block_id, address
             )",
            [],
        )
        .map_err(|e| e.to_string())?;
        conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS credits_block_address
             ON credits(block_id, address);",
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, String> {
        self.conn.lock().map_err(|_| "db lock poisoned".into())
    }

    /// Last saved vardiff difficulty for `address`, if the worker row exists.
    pub fn worker_difficulty(&self, address: &str) -> Result<Option<u64>, String> {
        let c = self.lock()?;
        let v: Option<i64> = c
            .query_row(
                "SELECT difficulty FROM workers WHERE address=?1",
                params![address],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        Ok(v.and_then(|d| u64::try_from(d).ok()).filter(|d| *d > 0))
    }

    /// Upsert a worker.
    pub fn touch_worker(&self, address: &str, difficulty: u64, now: u64) -> Result<(), String> {
        let c = self.lock()?;
        c.execute(
            "INSERT INTO workers(address, last_seen, difficulty, shares) VALUES (?1, ?2, ?3, 0)
             ON CONFLICT(address) DO UPDATE SET last_seen=?2, difficulty=?3",
            params![address, now as i64, difficulty as i64],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Record an accepted share and bump the worker row in one transaction.
    pub fn insert_share(
        &self,
        address: &str,
        template: &str,
        nonce: u64,
        difficulty: u64,
        height: u64,
        now: u64,
    ) -> Result<(), String> {
        let mut c = self.lock()?;
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO workers(address, last_seen, difficulty, shares) VALUES (?1, ?2, ?3, 0)
             ON CONFLICT(address) DO UPDATE SET last_seen=?2, difficulty=?3",
            params![address, now as i64, difficulty as i64],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO shares(address, template, nonce, difficulty, height, ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                address,
                template,
                nonce.to_string(),
                difficulty as i64,
                height as i64,
                now as i64
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE workers SET shares = shares + 1, last_seen=?2 WHERE address=?1",
            params![address, now as i64],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Last `window` shares as `(address, difficulty)`.
    pub fn recent_shares(&self, window: u64) -> Result<Vec<(String, u64)>, String> {
        let c = self.lock()?;
        let mut stmt = c
            .prepare("SELECT address, difficulty FROM shares ORDER BY id DESC LIMIT ?1")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![window as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
            })
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    /// Record a found block and its PPLNS credits atomically.
    ///
    /// A second canonical block at the same height orphans the previous one and reverses
    /// its still-immature credits before the new credits are applied.
    pub fn record_found_block(&self, found: FoundBlock<'_>) -> Result<(), String> {
        let mut c = self.lock()?;
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT block_id FROM blocks WHERE height=?1 AND status != 'orphaned'",
                params![found.height as i64],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(prev) = existing {
            if prev == found.block_id {
                tx.commit().map_err(|e| e.to_string())?;
                return Ok(());
            }
            Self::orphan_block_tx(&tx, &prev)?;
        }
        tx.execute(
            "INSERT INTO blocks(block_id, height, template, nonce, reward, status)
             VALUES (?1, ?2, ?3, ?4, ?5, 'immature')",
            params![
                found.block_id,
                found.height as i64,
                found.template,
                found.nonce.to_string(),
                found.reward.to_string()
            ],
        )
        .map_err(|e| e.to_string())?;
        for (address, amount) in found.credits {
            if *amount == 0 {
                continue;
            }
            tx.execute(
                "INSERT INTO credits(address, height, block_id, amount, mature_at, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'immature')",
                params![
                    address,
                    found.height as i64,
                    found.block_id,
                    amount.to_string(),
                    found.mature_at as i64
                ],
            )
            .map_err(|e| e.to_string())?;
            Self::add_balance(&tx, address, *amount, 0, 0, 0)?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    fn orphan_block_tx(tx: &rusqlite::Transaction<'_>, block_id: &str) -> Result<(), String> {
        let mut stmt = tx
            .prepare(
                "SELECT address, amount, state FROM credits WHERE block_id=?1 AND state='immature'",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![block_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row.map_err(|e| e.to_string())?);
        }
        drop(stmt);
        for (address, amount, _) in items {
            let amt: u128 = amount.parse().unwrap_or(0);
            Self::add_balance(tx, &address, 0, 0, 0, 0)?;
            let (imm, pay, pend, paid) = Self::read_balance(tx, &address)?;
            let imm = imm.saturating_sub(amt);
            tx.execute(
                "UPDATE balances SET immature=?2, payable=?3, pending_payout=?4, paid=?5 WHERE address=?1",
                params![
                    address,
                    imm.to_string(),
                    pay.to_string(),
                    pend.to_string(),
                    paid.to_string()
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "UPDATE credits SET state='orphaned' WHERE block_id=?1 AND state='immature'",
            params![block_id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE blocks SET status='orphaned' WHERE block_id=?1",
            params![block_id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Mark a block orphaned and reverse immature credits.
    pub fn orphan_block(&self, block_id: &str) -> Result<(), String> {
        let mut c = self.lock()?;
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        Self::orphan_block_tx(&tx, block_id)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Immature blocks whose maturity height has been reached.
    pub fn immature_ready(
        &self,
        tip_height: u64,
        maturity: u64,
    ) -> Result<Vec<ImmatureBlock>, String> {
        let c = self.lock()?;
        let mut stmt = c
            .prepare(
                "SELECT block_id, height FROM blocks
                 WHERE status='immature' AND height + ?1 <= ?2",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![maturity as i64, tip_height as i64], |r| {
                Ok(ImmatureBlock {
                    block_id: r.get(0)?,
                    height: r.get::<_, i64>(1)? as u64,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    /// Promote one confirmed canonical block's immature credits to payable.
    pub fn promote_block(&self, block_id: &str) -> Result<(), String> {
        let mut c = self.lock()?;
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut stmt = tx
            .prepare(
                "SELECT id, address, amount FROM credits WHERE block_id=?1 AND state='immature'",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![block_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row.map_err(|e| e.to_string())?);
        }
        drop(stmt);
        for (id, address, amount) in items {
            let amt: u128 = amount.parse().unwrap_or(0);
            let (imm, pay, pend, paid) = Self::read_balance(&tx, &address)?;
            let imm = imm.saturating_sub(amt);
            let pay = pay.saturating_add(amt);
            tx.execute(
                "INSERT INTO balances(address, immature, payable, pending_payout, paid)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(address) DO UPDATE SET immature=?2, payable=?3, pending_payout=?4, paid=?5",
                params![
                    address,
                    imm.to_string(),
                    pay.to_string(),
                    pend.to_string(),
                    paid.to_string()
                ],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "UPDATE credits SET state='payable' WHERE id=?1 AND state='immature'",
                params![id],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "UPDATE blocks SET status='mature' WHERE block_id=?1 AND status='immature'",
            params![block_id],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    fn add_balance(
        c: &Connection,
        address: &str,
        immature_delta: u128,
        payable_delta: u128,
        pending_delta: u128,
        paid_delta: u128,
    ) -> Result<(), String> {
        let (imm, pay, pend, paid) = Self::read_balance(c, address)?;
        let imm = imm.saturating_add(immature_delta);
        let pay = pay.saturating_add(payable_delta);
        let pend = pend.saturating_add(pending_delta);
        let paid = paid.saturating_add(paid_delta);
        c.execute(
            "INSERT INTO balances(address, immature, payable, pending_payout, paid)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(address) DO UPDATE SET immature=?2, payable=?3, pending_payout=?4, paid=?5",
            params![
                address,
                imm.to_string(),
                pay.to_string(),
                pend.to_string(),
                paid.to_string()
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn read_balance(c: &Connection, address: &str) -> Result<(u128, u128, u128, u128), String> {
        let mut stmt = c
            .prepare(
                "SELECT immature, payable, pending_payout, paid FROM balances WHERE address=?1",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query(params![address]).map_err(|e| e.to_string())?;
        if let Some(r) = rows.next().map_err(|e| e.to_string())? {
            let imm: String = r.get(0).map_err(|e| e.to_string())?;
            let pay: String = r.get(1).map_err(|e| e.to_string())?;
            let pend: String = r.get(2).map_err(|e| e.to_string())?;
            let paid: String = r.get(3).map_err(|e| e.to_string())?;
            Ok((
                imm.parse().unwrap_or(0),
                pay.parse().unwrap_or(0),
                pend.parse().unwrap_or(0),
                paid.parse().unwrap_or(0),
            ))
        } else {
            Ok((0, 0, 0, 0))
        }
    }

    /// Payable balances at or above `threshold`.
    pub fn payable_above(&self, threshold: u128) -> Result<Vec<(String, u128)>, String> {
        let c = self.lock()?;
        let mut stmt = c
            .prepare("SELECT address, payable FROM balances")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            let (a, p) = row.map_err(|e| e.to_string())?;
            let v: u128 = p.parse().unwrap_or(0);
            if v >= threshold && v > 0 {
                out.push((a, v));
            }
        }
        Ok(out)
    }

    /// Unresolved payout batch, if any.
    pub fn pending_batch(&self) -> Result<Option<PayoutBatch>, String> {
        let c = self.lock()?;
        let mut stmt = c
            .prepare(
                "SELECT batch_id, txid, sender_nonce, valid_until, status, signed_tx
                 FROM payout_batches
                 WHERE status IN ('prepared','signed','broadcasting','pending')
                 ORDER BY batch_id ASC LIMIT 1",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        let Some(r) = rows.next().map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let batch_id = r.get::<_, i64>(0).map_err(|e| e.to_string())? as u64;
        let txid: Option<String> = r.get(1).map_err(|e| e.to_string())?;
        let sender_nonce = r.get::<_, i64>(2).map_err(|e| e.to_string())? as u64;
        let valid_until = r.get::<_, i64>(3).map_err(|e| e.to_string())? as u64;
        let status: String = r.get(4).map_err(|e| e.to_string())?;
        let signed_tx: Option<String> = r.get(5).map_err(|e| e.to_string())?;
        drop(rows);
        drop(stmt);
        let mut items_stmt = c
            .prepare("SELECT address, amount FROM payout_batch_items WHERE batch_id=?1")
            .map_err(|e| e.to_string())?;
        let item_rows = items_stmt
            .query_map(params![batch_id as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        let mut items = Vec::new();
        for row in item_rows {
            let (a, amt) = row.map_err(|e| e.to_string())?;
            items.push((a, amt.parse().unwrap_or(0)));
        }
        Ok(Some(PayoutBatch {
            batch_id,
            txid,
            sender_nonce,
            valid_until,
            status,
            signed_tx,
            items,
        }))
    }

    /// Reserve payable balances into a new pending batch. Fails if another batch is open.
    pub fn begin_payout_batch(
        &self,
        sender_nonce: u64,
        valid_until: u64,
        items: &[(String, u128)],
        now: u64,
    ) -> Result<u64, String> {
        if items.is_empty() {
            return Err("empty payout batch".into());
        }
        let mut c = self.lock()?;
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let open: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM payout_batches
                 WHERE status IN ('prepared','signed','broadcasting','pending')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if open > 0 {
            return Err("unresolved payout batch".into());
        }
        let current: u64 = tx
            .query_row(
                "SELECT value FROM meta WHERE key='next_batch_id'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        let next = current.saturating_add(1);
        tx.execute(
            "INSERT INTO meta(key, value) VALUES ('next_batch_id', ?1)
             ON CONFLICT(key) DO UPDATE SET value=?1",
            params![next.to_string()],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO payout_batches(batch_id, txid, sender_nonce, valid_until, status, signed_tx, created_at)
             VALUES (?1, NULL, ?2, ?3, 'prepared', NULL, ?4)",
            params![current as i64, sender_nonce as i64, valid_until as i64, now as i64],
        )
        .map_err(|e| e.to_string())?;
        for (address, amount) in items {
            let (imm, pay, pend, paid) = Self::read_balance(&tx, address)?;
            if pay < *amount {
                return Err(format!("insufficient payable for {address}"));
            }
            let pay = pay - *amount;
            let pend = pend.saturating_add(*amount);
            tx.execute(
                "UPDATE balances SET immature=?2, payable=?3, pending_payout=?4, paid=?5 WHERE address=?1",
                params![
                    address,
                    imm.to_string(),
                    pay.to_string(),
                    pend.to_string(),
                    paid.to_string()
                ],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO payout_batch_items(batch_id, address, amount) VALUES (?1, ?2, ?3)",
                params![current as i64, address, amount.to_string()],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(current)
    }

    /// Persist the signed tx before broadcast.
    pub fn attach_signed_tx(
        &self,
        batch_id: u64,
        txid: &str,
        signed_tx: &str,
    ) -> Result<(), String> {
        let c = self.lock()?;
        c.execute(
            "UPDATE payout_batches SET txid=?2, signed_tx=?3, status='signed'
             WHERE batch_id=?1 AND status IN ('prepared','signed')",
            params![batch_id as i64, txid, signed_tx],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Mark a batch as broadcast / awaiting receipt.
    pub fn mark_batch_pending(&self, batch_id: u64) -> Result<(), String> {
        let c = self.lock()?;
        c.execute(
            "UPDATE payout_batches SET status='pending' WHERE batch_id=?1",
            params![batch_id as i64],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Confirm a batch: pending_payout → paid.
    pub fn confirm_batch(&self, batch_id: u64) -> Result<(), String> {
        let mut c = self.lock()?;
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let status: String = tx
            .query_row(
                "SELECT status FROM payout_batches WHERE batch_id=?1",
                params![batch_id as i64],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if status == "confirmed" {
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(());
        }
        let mut stmt = tx
            .prepare("SELECT address, amount FROM payout_batch_items WHERE batch_id=?1")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![batch_id as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row.map_err(|e| e.to_string())?);
        }
        drop(stmt);
        for (address, amount) in items {
            let amt: u128 = amount.parse().unwrap_or(0);
            let (imm, pay, pend, paid) = Self::read_balance(&tx, &address)?;
            let pend = pend.saturating_sub(amt);
            let paid = paid.saturating_add(amt);
            tx.execute(
                "UPDATE balances SET immature=?2, payable=?3, pending_payout=?4, paid=?5 WHERE address=?1",
                params![
                    address,
                    imm.to_string(),
                    pay.to_string(),
                    pend.to_string(),
                    paid.to_string()
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "UPDATE payout_batches SET status='confirmed' WHERE batch_id=?1",
            params![batch_id as i64],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Refund a failed or expired batch: pending_payout → payable.
    pub fn refund_batch(&self, batch_id: u64) -> Result<(), String> {
        let mut c = self.lock()?;
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let status: String = tx
            .query_row(
                "SELECT status FROM payout_batches WHERE batch_id=?1",
                params![batch_id as i64],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if status == "refunded" || status == "confirmed" {
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(());
        }
        let mut stmt = tx
            .prepare("SELECT address, amount FROM payout_batch_items WHERE batch_id=?1")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![batch_id as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row.map_err(|e| e.to_string())?);
        }
        drop(stmt);
        for (address, amount) in items {
            let amt: u128 = amount.parse().unwrap_or(0);
            let (imm, pay, pend, paid) = Self::read_balance(&tx, &address)?;
            let pend = pend.saturating_sub(amt);
            let pay = pay.saturating_add(amt);
            tx.execute(
                "UPDATE balances SET immature=?2, payable=?3, pending_payout=?4, paid=?5 WHERE address=?1",
                params![
                    address,
                    imm.to_string(),
                    pay.to_string(),
                    pend.to_string(),
                    paid.to_string()
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "UPDATE payout_batches SET status='refunded' WHERE batch_id=?1",
            params![batch_id as i64],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Quarantine an invalid payable recipient so it cannot stall honest payouts.
    pub fn quarantine(&self, address: &str, reason: &str) -> Result<(), String> {
        let mut c = self.lock()?;
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let (imm, pay, pend, paid) = Self::read_balance(&tx, address)?;
        tx.execute(
            "INSERT INTO quarantined(address, reason, amount) VALUES (?1, ?2, ?3)
             ON CONFLICT(address) DO UPDATE SET reason=?2, amount=?3",
            params![address, reason, pay.to_string()],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE balances SET payable='0', immature=?2, pending_payout=?3, paid=?4 WHERE address=?1",
            params![address, imm.to_string(), pend.to_string(), paid.to_string()],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Peek the next batch id without incrementing (dry-run).
    pub fn peek_batch_id(&self) -> Result<u64, String> {
        let c = self.lock()?;
        let current: u64 = c
            .query_row(
                "SELECT value FROM meta WHERE key='next_batch_id'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        Ok(current)
    }

    /// Sum of share difficulties recorded at or after `since`.
    pub fn difficulty_since(&self, since: u64) -> Result<u64, String> {
        let c = self.lock()?;
        let v: i64 = c
            .query_row(
                "SELECT COALESCE(SUM(difficulty), 0) FROM shares WHERE ts >= ?1",
                params![since as i64],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(v as u64)
    }

    /// Number of shares recorded at or after `since`.
    pub fn shares_count_since(&self, since: u64) -> Result<u64, String> {
        let c = self.lock()?;
        let v: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM shares WHERE ts >= ?1",
                params![since as i64],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(v as u64)
    }

    /// Blocks found by this pool, excluding orphaned blocks.
    pub fn found_block_count(&self) -> Result<u64, String> {
        let c = self.lock()?;
        let v: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM blocks WHERE status != 'orphaned'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(v as u64)
    }

    /// Sum of confirmed payouts to all miners, in base units (1 BBC = 10^18).
    pub fn total_paid_base_units(&self) -> Result<u128, String> {
        let c = self.lock()?;
        let mut stmt = c
            .prepare("SELECT paid FROM balances")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        let mut total: u128 = 0;
        for row in rows {
            let raw = row.map_err(|e| e.to_string())?;
            let v: u128 = raw.trim().parse().map_err(|_| "bad paid amount")?;
            total = total.checked_add(v).ok_or("paid total overflow")?;
        }
        Ok(total)
    }

    /// Drop old shares while retaining the newest `keep` rows.
    pub fn prune_shares(&self, older_than: u64, keep: u64) -> Result<(), String> {
        let c = self.lock()?;
        c.execute(
            "DELETE FROM shares WHERE ts < ?1 AND id NOT IN (
                SELECT id FROM shares ORDER BY id DESC LIMIT ?2
             )",
            params![older_than as i64, keep as i64],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Workers seen at or after `since`.
    pub fn active_workers(&self, since: u64) -> Result<u64, String> {
        let c = self.lock()?;
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM workers WHERE last_seen >= ?1",
                params![since as i64],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(n as u64)
    }

    /// Most recent confirmed payout batches, newest first (bounded by `limit`).
    ///
    /// Only batches whose on-chain payout confirmed are returned; refunded or
    /// in-flight batches are skipped. Amounts are summed in base units.
    pub fn recent_confirmed_payouts(&self, limit: u64) -> Result<Vec<PayoutBatchSummary>, String> {
        let c = self.lock()?;
        let mut stmt = c
            .prepare(
                "SELECT batch_id, txid, created_at FROM payout_batches
                 WHERE status='confirmed' AND txid IS NOT NULL
                 ORDER BY batch_id DESC LIMIT ?1",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![limit.min(100) as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)? as u64,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)? as u64,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut batches = Vec::new();
        for row in rows {
            let (batch_id, txid, created_at) = row.map_err(|e| e.to_string())?;
            batches.push((batch_id, txid, created_at));
        }
        drop(stmt);
        let mut items = c
            .prepare("SELECT amount FROM payout_batch_items WHERE batch_id=?1")
            .map_err(|e| e.to_string())?;
        let mut out = Vec::with_capacity(batches.len());
        for (batch_id, txid, created_at) in batches {
            let amounts = items
                .query_map(params![batch_id as i64], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            let mut miners: u64 = 0;
            let mut total: u128 = 0;
            for a in amounts {
                let raw = a.map_err(|e| e.to_string())?;
                let v: u128 = raw.trim().parse().map_err(|_| "bad payout amount")?;
                total = total.checked_add(v).ok_or("payout total overflow")?;
                miners += 1;
            }
            out.push(PayoutBatchSummary {
                batch_id,
                txid,
                created_at,
                miners,
                total: total.to_string(),
            });
        }
        Ok(out)
    }

    /// Number of confirmed payout batches.
    pub fn confirmed_payout_count(&self) -> Result<u64, String> {
        let c = self.lock()?;
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM payout_batches WHERE status='confirmed' AND txid IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(n as u64)
    }

    /// Bounded miner lookup. Recent payouts are capped at `payout_limit`.
    pub fn miner_lookup(
        &self,
        address: &str,
        hashrate_since: u64,
        active_since: u64,
        payout_limit: u64,
    ) -> Result<MinerLookup, String> {
        let c = self.lock()?;
        let worker = c
            .query_row(
                "SELECT last_seen, difficulty, shares FROM workers WHERE address=?1",
                params![address],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)? as u64,
                        r.get::<_, i64>(1)? as u64,
                        r.get::<_, i64>(2)? as u64,
                    ))
                },
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let (imm, pay, pend, paid) = Self::read_balance(&c, address)?;
        let diff: i64 = c
            .query_row(
                "SELECT COALESCE(SUM(difficulty), 0) FROM shares WHERE address=?1 AND ts>=?2",
                params![address, hashrate_since as i64],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let mut stmt = c
            .prepare(
                "SELECT b.batch_id, b.txid, b.status, i.amount, b.created_at
                 FROM payout_batch_items i
                 JOIN payout_batches b ON b.batch_id = i.batch_id
                 WHERE i.address=?1
                 ORDER BY b.batch_id DESC
                 LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![address, payout_limit as i64], |r| {
                Ok(PayoutRow {
                    batch_id: r.get::<_, i64>(0)? as u64,
                    txid: r.get::<_, Option<String>>(1)?,
                    status: r.get::<_, String>(2)?,
                    amount: r.get::<_, String>(3)?,
                    created_at: r.get::<_, i64>(4)? as u64,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut payouts = Vec::new();
        for row in rows {
            payouts.push(row.map_err(|e| e.to_string())?);
        }
        let (last_seen, difficulty, shares) = worker.unwrap_or((0, 0, 0));
        Ok(MinerLookup {
            address: address.to_string(),
            known: last_seen > 0 || imm > 0 || pay > 0 || pend > 0 || paid > 0,
            active: last_seen >= active_since && last_seen > 0,
            last_seen,
            difficulty,
            shares,
            hashrate_hps: diff as u64,
            immature: imm.to_string(),
            payable: pay.to_string(),
            pending: pend.to_string(),
            paid: paid.to_string(),
            payouts,
        })
    }

    /// Snapshot stats. `miner_limit` bounds the miners array.
    pub fn stats(&self, miner_limit: u64) -> Result<StoreStats, String> {
        let c = self.lock()?;
        let workers: i64 = c
            .query_row("SELECT COUNT(*) FROM workers", [], |r| r.get(0))
            .unwrap_or(0);
        let shares: i64 = c
            .query_row("SELECT COUNT(*) FROM shares", [], |r| r.get(0))
            .unwrap_or(0);
        let mut stmt = c
            .prepare(
                "SELECT height, reward, status, block_id FROM blocks ORDER BY height DESC LIMIT 20",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok(BlockRow {
                    height: r.get::<_, i64>(0)? as u64,
                    reward: r.get::<_, String>(1)?,
                    status: r.get::<_, String>(2)?,
                    block_id: r.get::<_, String>(3)?,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut blocks = Vec::new();
        for row in rows {
            blocks.push(row.map_err(|e| e.to_string())?);
        }
        let mut stmt = c
            .prepare(
                "SELECT address, immature, payable, paid, shares
                 FROM workers LEFT JOIN balances USING(address)
                 ORDER BY shares DESC LIMIT ?1",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![miner_limit as i64], |r| {
                Ok(MinerRow {
                    address: r.get::<_, String>(0)?,
                    immature: r.get::<_, Option<String>>(1)?.unwrap_or_else(|| "0".into()),
                    payable: r.get::<_, Option<String>>(2)?.unwrap_or_else(|| "0".into()),
                    paid: r.get::<_, Option<String>>(3)?.unwrap_or_else(|| "0".into()),
                    shares: r.get::<_, i64>(4)? as u64,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut miners = Vec::new();
        for row in rows {
            miners.push(row.map_err(|e| e.to_string())?);
        }
        Ok(StoreStats {
            workers: workers as u64,
            shares: shares as u64,
            blocks,
            miners,
        })
    }

    /// Test helper: credit a payable balance directly.
    #[cfg(test)]
    pub fn set_payable_for_test(&self, address: &str, amount: u128) -> Result<(), String> {
        let c = self.lock()?;
        c.execute(
            "INSERT INTO balances(address, immature, payable, pending_payout, paid)
             VALUES (?1, '0', ?2, '0', '0')
             ON CONFLICT(address) DO UPDATE SET payable=?2",
            params![address, amount.to_string()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Test helper: read payable.
    #[cfg(test)]
    pub fn payable_of(&self, address: &str) -> Result<u128, String> {
        let c = self.lock()?;
        Ok(Self::read_balance(&c, address)?.1)
    }

    /// Test helper: read pending payout.
    #[cfg(test)]
    pub fn pending_of(&self, address: &str) -> Result<u128, String> {
        let c = self.lock()?;
        Ok(Self::read_balance(&c, address)?.2)
    }

    /// Test helper: read paid.
    #[cfg(test)]
    pub fn paid_of(&self, address: &str) -> Result<u128, String> {
        let c = self.lock()?;
        Ok(Self::read_balance(&c, address)?.3)
    }

    /// Test helper: read immature.
    #[cfg(test)]
    pub fn immature_of(&self, address: &str) -> Result<u128, String> {
        let c = self.lock()?;
        Ok(Self::read_balance(&c, address)?.0)
    }
}

/// One found block.
#[derive(Clone, Debug, serde::Serialize)]
pub struct BlockRow {
    /// Height.
    pub height: u64,
    /// Reward.
    pub reward: String,
    /// immature / mature / orphaned.
    pub status: String,
    /// Block id.
    pub block_id: String,
}

/// Per-miner stats.
#[derive(Clone, Debug, serde::Serialize)]
pub struct MinerRow {
    /// Address.
    pub address: String,
    /// Immature.
    pub immature: String,
    /// Payable.
    pub payable: String,
    /// Paid.
    pub paid: String,
    /// Share count.
    pub shares: u64,
}

/// Aggregate store stats.
#[derive(Clone, Debug, serde::Serialize)]
pub struct StoreStats {
    /// Worker count.
    pub workers: u64,
    /// Share count.
    pub shares: u64,
    /// Recent blocks.
    pub blocks: Vec<BlockRow>,
    /// Miners.
    pub miners: Vec<MinerRow>,
}

/// One confirmed payout batch for the public recent-payouts list.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PayoutBatchSummary {
    /// Batch id.
    pub batch_id: u64,
    /// Transaction id.
    pub txid: Option<String>,
    /// Unix seconds when the batch was created.
    pub created_at: u64,
    /// Number of miner addresses paid in this batch.
    pub miners: u64,
    /// Total paid to miners in this batch, base units.
    pub total: String,
}

/// One payout row for miner lookup.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PayoutRow {
    /// Batch id.
    pub batch_id: u64,
    /// Transaction id, if signed.
    pub txid: Option<String>,
    /// Batch status.
    pub status: String,
    /// Amount in base units.
    pub amount: String,
    /// Unix seconds.
    pub created_at: u64,
}

/// Bounded miner lookup result.
#[derive(Clone, Debug, serde::Serialize)]
pub struct MinerLookup {
    /// Canonical address.
    pub address: String,
    /// Whether the pool has seen this miner.
    pub known: bool,
    /// Recently seen worker.
    pub active: bool,
    /// Last share / authorize time.
    pub last_seen: u64,
    /// Current vardiff difficulty.
    pub difficulty: u64,
    /// Lifetime accepted shares.
    pub shares: u64,
    /// Sum of share difficulties in the hashrate window (caller divides by seconds).
    pub hashrate_hps: u64,
    /// Immature balance.
    pub immature: String,
    /// Payable balance.
    pub payable: String,
    /// Pending payout balance.
    pub pending: String,
    /// Paid balance.
    pub paid: String,
    /// Recent payouts (bounded).
    pub payouts: Vec<PayoutRow>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bbc-pool-{name}-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&dir);
        dir
    }

    #[test]
    fn maturity_requires_explicit_promote() {
        let dir = tmp("mature");
        let s = Store::open(&dir).unwrap();
        s.record_found_block(FoundBlock {
            block_id: "aa",
            height: 10,
            template: "t",
            nonce: 1,
            reward: 50,
            mature_at: 130,
            credits: &[("bbc1a".into(), 50)],
        })
        .unwrap();
        assert!(s.immature_ready(129, 120).unwrap().is_empty());
        assert_eq!(s.immature_ready(130, 120).unwrap().len(), 1);
        assert_eq!(s.payable_of("bbc1a").unwrap(), 0);
        s.promote_block("aa").unwrap();
        assert_eq!(s.payable_of("bbc1a").unwrap(), 50);
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn same_height_second_block_does_not_double_credit() {
        let dir = tmp("reorg");
        let s = Store::open(&dir).unwrap();
        s.record_found_block(FoundBlock {
            block_id: "aa",
            height: 10,
            template: "t",
            nonce: 1,
            reward: 50,
            mature_at: 130,
            credits: &[("bbc1a".into(), 50)],
        })
        .unwrap();
        s.record_found_block(FoundBlock {
            block_id: "bb",
            height: 10,
            template: "t2",
            nonce: 2,
            reward: 50,
            mature_at: 130,
            credits: &[("bbc1a".into(), 50)],
        })
        .unwrap();
        assert_eq!(s.immature_of("bbc1a").unwrap(), 50);
        s.promote_block("aa").unwrap();
        assert_eq!(s.payable_of("bbc1a").unwrap(), 0);
        s.promote_block("bb").unwrap();
        assert_eq!(s.payable_of("bbc1a").unwrap(), 50);
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn orphan_reverses_immature_credit() {
        let dir = tmp("orphan");
        let s = Store::open(&dir).unwrap();
        s.record_found_block(FoundBlock {
            block_id: "aa",
            height: 10,
            template: "t",
            nonce: 1,
            reward: 50,
            mature_at: 130,
            credits: &[("bbc1a".into(), 50)],
        })
        .unwrap();
        s.orphan_block("aa").unwrap();
        assert_eq!(s.immature_of("bbc1a").unwrap(), 0);
        s.promote_block("aa").unwrap();
        assert_eq!(s.payable_of("bbc1a").unwrap(), 0);
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn payout_batch_is_exclusive_and_crash_safe() {
        let dir = tmp("payout");
        let s = Store::open(&dir).unwrap();
        s.set_payable_for_test("bbc1a", 40).unwrap();
        let id = s
            .begin_payout_batch(3, 200, &[("bbc1a".into(), 40)], 1)
            .unwrap();
        assert_eq!(s.payable_of("bbc1a").unwrap(), 0);
        assert_eq!(s.pending_of("bbc1a").unwrap(), 40);
        assert!(
            s.begin_payout_batch(4, 201, &[("bbc1a".into(), 40)], 2)
                .is_err()
        );
        drop(s);
        let s = Store::open(&dir).unwrap();
        let pending = s.pending_batch().unwrap().unwrap();
        assert_eq!(pending.batch_id, id);
        assert_eq!(s.payable_of("bbc1a").unwrap(), 0);
        s.confirm_batch(id).unwrap();
        assert_eq!(s.pending_of("bbc1a").unwrap(), 0);
        assert_eq!(s.paid_of("bbc1a").unwrap(), 40);
        s.confirm_batch(id).unwrap();
        assert_eq!(s.paid_of("bbc1a").unwrap(), 40);
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn refund_restores_payable() {
        let dir = tmp("refund");
        let s = Store::open(&dir).unwrap();
        s.set_payable_for_test("bbc1a", 40).unwrap();
        let id = s
            .begin_payout_batch(1, 50, &[("bbc1a".into(), 40)], 1)
            .unwrap();
        s.refund_batch(id).unwrap();
        assert_eq!(s.payable_of("bbc1a").unwrap(), 40);
        assert_eq!(s.pending_of("bbc1a").unwrap(), 0);
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn peek_batch_id_does_not_increment() {
        let dir = tmp("peek");
        let s = Store::open(&dir).unwrap();
        assert_eq!(s.peek_batch_id().unwrap(), 1);
        assert_eq!(s.peek_batch_id().unwrap(), 1);
        s.set_payable_for_test("bbc1a", 10).unwrap();
        let id = s
            .begin_payout_batch(1, 10, &[("bbc1a".into(), 10)], 1)
            .unwrap();
        assert_eq!(id, 1);
        assert_eq!(s.peek_batch_id().unwrap(), 2);
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn worker_difficulty_round_trips_gpu_scale_values() {
        let dir = tmp("worker-diff");
        let s = Store::open(&dir).unwrap();
        assert_eq!(s.worker_difficulty("bbc1a").unwrap(), None);
        s.insert_share("bbc1a", "t", 1, 40_000_000, 1, 10).unwrap();
        assert_eq!(s.worker_difficulty("bbc1a").unwrap(), Some(40_000_000));
        s.touch_worker("bbc1a", 1u64 << 48, 11).unwrap();
        assert_eq!(s.worker_difficulty("bbc1a").unwrap(), Some(1u64 << 48));
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn prune_keeps_recent_shares() {
        let dir = tmp("prune");
        let s = Store::open(&dir).unwrap();
        s.insert_share("bbc1a", "t", 1, 1, 1, 10).unwrap();
        s.insert_share("bbc1a", "t", 2, 1, 1, 20).unwrap();
        s.insert_share("bbc1a", "t", 3, 1, 1, 10_000).unwrap();
        s.prune_shares(100, 2).unwrap();
        let stats = s.stats(10).unwrap();
        assert_eq!(stats.shares, 2);
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn migrates_legacy_credits_block_id() {
        let dir = tmp("legacy-credits");
        {
            let conn = rusqlite::Connection::open(&dir).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE credits (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    address TEXT NOT NULL,
                    height INTEGER NOT NULL,
                    amount TEXT NOT NULL,
                    mature_at INTEGER NOT NULL,
                    state TEXT NOT NULL
                );
                INSERT INTO credits(address, height, amount, mature_at, state)
                VALUES ('bbc1a', 10, '50', 130, 'immature');
                ",
            )
            .unwrap();
        }
        let s = Store::open(&dir).unwrap();
        let conn = rusqlite::Connection::open(&dir).unwrap();
        let block_id: String = conn
            .query_row(
                "SELECT block_id FROM credits WHERE address='bbc1a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(block_id, "legacy-10");
        let has_col: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('credits') WHERE name='block_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_col, 1);
        drop(s);
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn begin_payout_batch_keeps_caller_valid_until() {
        let dir = tmp("valid-until");
        let s = Store::open(&dir).unwrap();
        s.set_payable_for_test("bbc1a", 10).unwrap();
        let id = s
            .begin_payout_batch(7, 250, &[("bbc1a".into(), 10)], 1)
            .unwrap();
        let pending = s.pending_batch().unwrap().unwrap();
        assert_eq!(pending.batch_id, id);
        assert_eq!(pending.valid_until, 250);
        assert_eq!(pending.sender_nonce, 7);
        let _ = std::fs::remove_file(&dir);
    }
}
