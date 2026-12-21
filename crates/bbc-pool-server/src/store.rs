//! SQLite persistence for workers, shares, rounds, blocks, and balances.

use rusqlite::{Connection, params};
use std::path::Path;
use std::sync::Mutex;

/// Pool database.
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// Open or create the database.
    pub fn open(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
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
            CREATE TABLE IF NOT EXISTS blocks (
                height INTEGER PRIMARY KEY,
                template TEXT NOT NULL,
                nonce TEXT NOT NULL,
                reward TEXT NOT NULL,
                status TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS balances (
                address TEXT PRIMARY KEY,
                immature TEXT NOT NULL,
                payable TEXT NOT NULL,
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
                amount TEXT NOT NULL,
                mature_at INTEGER NOT NULL,
                state TEXT NOT NULL
            );
            ",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, String> {
        self.conn.lock().map_err(|_| "db lock poisoned".into())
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

    /// Record an accepted share.
    pub fn insert_share(
        &self,
        address: &str,
        template: &str,
        nonce: u64,
        difficulty: u64,
        height: u64,
        now: u64,
    ) -> Result<(), String> {
        let c = self.lock()?;
        c.execute(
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
        c.execute(
            "UPDATE workers SET shares = shares + 1, last_seen=?2 WHERE address=?1",
            params![address, now as i64],
        )
        .map_err(|e| e.to_string())?;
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

    /// Record a found block.
    pub fn insert_block(
        &self,
        height: u64,
        template: &str,
        nonce: u64,
        reward: u128,
    ) -> Result<(), String> {
        let c = self.lock()?;
        c.execute(
            "INSERT OR REPLACE INTO blocks(height, template, nonce, reward, status)
             VALUES (?1, ?2, ?3, ?4, 'immature')",
            params![
                height as i64,
                template,
                nonce.to_string(),
                reward.to_string()
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Credit immature PPLNS amounts.
    pub fn credit_immature(
        &self,
        address: &str,
        height: u64,
        amount: u128,
        mature_at: u64,
    ) -> Result<(), String> {
        let c = self.lock()?;
        c.execute(
            "INSERT INTO credits(address, height, amount, mature_at, state)
             VALUES (?1, ?2, ?3, ?4, 'immature')",
            params![address, height as i64, amount.to_string(), mature_at as i64],
        )
        .map_err(|e| e.to_string())?;
        Self::add_balance(&c, address, amount, 0)?;
        Ok(())
    }

    fn add_balance(
        c: &Connection,
        address: &str,
        immature_delta: u128,
        payable_delta: u128,
    ) -> Result<(), String> {
        let (imm, pay, paid) = Self::read_balance(c, address)?;
        let imm = imm.saturating_add(immature_delta);
        let pay = pay.saturating_add(payable_delta);
        c.execute(
            "INSERT INTO balances(address, immature, payable, paid) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(address) DO UPDATE SET immature=?2, payable=?3, paid=?4",
            params![address, imm.to_string(), pay.to_string(), paid.to_string()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn read_balance(c: &Connection, address: &str) -> Result<(u128, u128, u128), String> {
        let mut stmt = c
            .prepare("SELECT immature, payable, paid FROM balances WHERE address=?1")
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query(params![address]).map_err(|e| e.to_string())?;
        if let Some(r) = rows.next().map_err(|e| e.to_string())? {
            let imm: String = r.get(0).map_err(|e| e.to_string())?;
            let pay: String = r.get(1).map_err(|e| e.to_string())?;
            let paid: String = r.get(2).map_err(|e| e.to_string())?;
            Ok((
                imm.parse().unwrap_or(0),
                pay.parse().unwrap_or(0),
                paid.parse().unwrap_or(0),
            ))
        } else {
            Ok((0, 0, 0))
        }
    }

    /// Move matured credits to payable.
    pub fn mature(&self, height: u64) -> Result<(), String> {
        let c = self.lock()?;
        let mut stmt = c
            .prepare(
                "SELECT id, address, amount FROM credits WHERE state='immature' AND mature_at <= ?1",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![height as i64], |r| {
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
            let (imm, pay, paid) = Self::read_balance(&c, &address)?;
            let imm = imm.saturating_sub(amt);
            let pay = pay.saturating_add(amt);
            c.execute(
                "UPDATE balances SET immature=?2, payable=?3, paid=?4 WHERE address=?1",
                params![address, imm.to_string(), pay.to_string(), paid.to_string()],
            )
            .map_err(|e| e.to_string())?;
            c.execute(
                "UPDATE credits SET state='payable' WHERE id=?1",
                params![id],
            )
            .map_err(|e| e.to_string())?;
        }
        c.execute(
            "UPDATE blocks SET status='mature' WHERE status='immature' AND height + 120 <= ?1",
            params![height as i64],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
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

    /// Mark a payout as paid (live path).
    pub fn mark_paid(&self, address: &str, amount: u128) -> Result<(), String> {
        let c = self.lock()?;
        let (imm, pay, paid) = Self::read_balance(&c, address)?;
        let pay = pay.saturating_sub(amount);
        let paid = paid.saturating_add(amount);
        c.execute(
            "UPDATE balances SET immature=?2, payable=?3, paid=?4 WHERE address=?1",
            params![address, imm.to_string(), pay.to_string(), paid.to_string()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Allocate the next payout batch id.
    pub fn next_batch_id(&self) -> Result<u64, String> {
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
        let next = current.saturating_add(1);
        c.execute(
            "INSERT INTO meta(key, value) VALUES ('next_batch_id', ?1)
             ON CONFLICT(key) DO UPDATE SET value=?1",
            params![next.to_string()],
        )
        .map_err(|e| e.to_string())?;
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

    /// Snapshot stats.
    pub fn stats(&self) -> Result<StoreStats, String> {
        let c = self.lock()?;
        let workers: i64 = c
            .query_row("SELECT COUNT(*) FROM workers", [], |r| r.get(0))
            .unwrap_or(0);
        let shares: i64 = c
            .query_row("SELECT COUNT(*) FROM shares", [], |r| r.get(0))
            .unwrap_or(0);
        let mut stmt = c
            .prepare("SELECT height, reward, status FROM blocks ORDER BY height DESC LIMIT 20")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok(BlockRow {
                    height: r.get::<_, i64>(0)? as u64,
                    reward: r.get::<_, String>(1)?,
                    status: r.get::<_, String>(2)?,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut blocks = Vec::new();
        for row in rows {
            blocks.push(row.map_err(|e| e.to_string())?);
        }
        let mut stmt = c
            .prepare("SELECT address, immature, payable, paid, shares FROM workers LEFT JOIN balances USING(address)")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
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
}

/// One found block.
#[derive(Clone, Debug, serde::Serialize)]
pub struct BlockRow {
    /// Height.
    pub height: u64,
    /// Reward.
    pub reward: String,
    /// immature / mature.
    pub status: String,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maturity_moves_immature_to_payable() {
        let dir = std::env::temp_dir().join(format!("bbc-pool-test-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let s = Store::open(&dir).unwrap();
        s.touch_worker("bbc1test", 1, 1).unwrap();
        s.credit_immature("bbc1test", 10, 50, 130).unwrap();
        s.mature(129).unwrap();
        assert!(s.payable_above(1).unwrap().is_empty());
        s.mature(130).unwrap();
        let p = s.payable_above(1).unwrap();
        assert_eq!(p, vec![("bbc1test".into(), 50)]);
        let _ = std::fs::remove_file(&dir);
    }
}
