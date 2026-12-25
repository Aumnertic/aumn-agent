use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use hmac::{Hmac, Mac};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::RiskSeverity;
use super::audit_event::{AuditEvent, AuditEventKind, encode_hex};
use super::merkle_proof::{AuditConsistencyProof, AuditInclusionProof, MerkleAuditTree, hash_leaf};

type HmacSha256 = Hmac<Sha256>;

const GENESIS_PREV_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// Errors raised during audit ledger persistence, querying, or cryptographic verification.
#[derive(Debug, Error)]
pub enum AuditLedgerError {
    #[error("SQLite audit ledger error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error on JSONL audit ledger: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error in audit ledger: {0}")]
    Json(#[from] serde_json::Error),

    #[error("tamper detected at sequence #{seq}: {reason}")]
    TamperDetected { seq: u64, reason: String },
}

/// Sealed, hash-chained, HMAC-authenticated ledger entry persisted to SQLite or JSONL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedAuditRecord {
    pub seq: u64,
    pub event: AuditEvent,
    pub prev_chain_hash: String,
    pub event_hash: String,
    pub chain_hash: String,
    pub merkle_root: String,
    pub hmac_signature: String,
}

/// Signed Tree Head (STH) checkpoint anchoring the entire audit ledger up to `tree_size`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedLedgerCheckpoint {
    pub tree_size: usize,
    pub last_seq: u64,
    pub timestamp_ms: i64,
    pub chain_tip_hash: String,
    pub merkle_root_hex: String,
    pub checkpoint_hmac: String,
}

/// Report returned by `verify_full_chain` auditing every hash link, Merkle root, and HMAC tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerVerificationReport {
    pub verified_records: usize,
    pub final_chain_hash: String,
    pub final_merkle_root: String,
}

/// Filter parameters for structured audit trail inspection.
#[derive(Debug, Clone, Default)]
pub struct AuditQueryFilter {
    pub session_id: Option<String>,
    pub kind: Option<AuditEventKind>,
    pub min_severity: Option<RiskSeverity>,
    pub since_ms: Option<i64>,
    pub limit: usize,
}

/// SQLite-backed cryptographic hash-chained & Merkle-accumulated security audit ledger.
pub struct SqliteAuditLedger {
    conn: Connection,
    signing_key: Vec<u8>,
    merkle: MerkleAuditTree,
    last_seq: u64,
    last_chain_hash: String,
}

impl SqliteAuditLedger {
    pub fn open_in_memory(signing_key: impl Into<Vec<u8>>) -> Result<Self, AuditLedgerError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, signing_key.into())
    }

    pub fn open_path(
        path: &Path,
        signing_key: impl Into<Vec<u8>>,
    ) -> Result<Self, AuditLedgerError> {
        let conn = Connection::open(path)?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        Self::from_connection(conn, signing_key.into())
    }

    fn from_connection(conn: Connection, signing_key: Vec<u8>) -> Result<Self, AuditLedgerError> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS guardrail_audit_ledger (
                seq INTEGER PRIMARY KEY,
                timestamp_ms INTEGER NOT NULL,
                session_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                severity_ord INTEGER NOT NULL,
                event_json TEXT NOT NULL,
                prev_chain_hash TEXT NOT NULL,
                event_hash TEXT NOT NULL,
                chain_hash TEXT NOT NULL,
                merkle_root TEXT NOT NULL,
                hmac_signature TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_audit_session ON guardrail_audit_ledger(session_id, seq);
            CREATE INDEX IF NOT EXISTS idx_audit_kind ON guardrail_audit_ledger(kind, seq);",
        )?;

        let mut merkle = MerkleAuditTree::new();
        let mut last_seq = 0u64;
        let mut last_chain_hash = GENESIS_PREV_HASH.to_string();

        {
            let mut stmt = conn.prepare(
                "SELECT seq, chain_hash FROM guardrail_audit_ledger ORDER BY seq ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (seq, ch) = row?;
                merkle.push_prehashed_leaf(hash_leaf(ch.as_bytes()));
                last_seq = seq;
                last_chain_hash = ch;
            }
        }

        Ok(Self {
            conn,
            signing_key,
            merkle,
            last_seq,
            last_chain_hash,
        })
    }

    pub fn len(&self) -> usize {
        self.merkle.len()
    }

    pub fn is_empty(&self) -> bool {
        self.merkle.is_empty()
    }

    pub fn tip_chain_hash(&self) -> &str {
        &self.last_chain_hash
    }

    pub fn current_merkle_root(&self) -> String {
        self.merkle.root_hash_hex()
    }

    /// Appends a new `AuditEvent`, extending the SHA-256 hash chain, updating the RFC 6962 Merkle tree,
    /// signing the commitment with HMAC-SHA256, and persisting atomically to SQLite.
    pub fn append(&mut self, event: AuditEvent) -> Result<SealedAuditRecord, AuditLedgerError> {
        let seq = self.last_seq + 1;
        let prev_chain_hash = self.last_chain_hash.clone();
        let event_hash = event.canonical_sha256_hex();
        let chain_hash = compute_chain_hash(seq, event.timestamp_ms, &prev_chain_hash, &event_hash);

        let mut staged_merkle = self.merkle.clone();
        staged_merkle.append_record_bytes(chain_hash.as_bytes());
        let merkle_root = staged_merkle.root_hash_hex();
        let hmac_signature =
            compute_record_hmac(&self.signing_key, seq, &chain_hash, &merkle_root);
        let event_json = event.to_canonical_json();

        self.conn.execute(
            "INSERT INTO guardrail_audit_ledger (
                seq, timestamp_ms, session_id, kind, severity_ord, event_json,
                prev_chain_hash, event_hash, chain_hash, merkle_root, hmac_signature
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                seq,
                event.timestamp_ms,
                event.actor.session_id,
                event.kind.as_str(),
                severity_to_ord(event.severity),
                event_json,
                prev_chain_hash,
                event_hash,
                chain_hash,
                merkle_root,
                hmac_signature,
            ],
        )?;

        self.merkle = staged_merkle;
        self.last_seq = seq;
        self.last_chain_hash = chain_hash.clone();

        Ok(SealedAuditRecord {
            seq,
            event,
            prev_chain_hash,
            event_hash,
            chain_hash,
            merkle_root,
            hmac_signature,
        })
    }

    pub fn get_by_seq(&self, seq: u64) -> Result<Option<SealedAuditRecord>, AuditLedgerError> {
        let row = self
            .conn
            .query_row(
                "SELECT seq, event_json, prev_chain_hash, event_hash, chain_hash, merkle_root, hmac_signature
                 FROM guardrail_audit_ledger WHERE seq = ?1",
                params![seq],
                |r| {
                    Ok((
                        r.get::<_, u64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                },
            )
            .optional()?;

        match row {
            Some((s, ev_json, prev, ev_hash, ch, root, sig)) => {
                let event: AuditEvent = serde_json::from_str(&ev_json)?;
                Ok(Some(SealedAuditRecord {
                    seq: s,
                    event,
                    prev_chain_hash: prev,
                    event_hash: ev_hash,
                    chain_hash: ch,
                    merkle_root: root,
                    hmac_signature: sig,
                }))
            }
            None => Ok(None),
        }
    }

    /// Generates a cryptographic Merkle inclusion proof for `seq` (`1`-indexed) against the current ledger size.
    pub fn inclusion_proof_for_seq(&self, seq: u64) -> Option<AuditInclusionProof> {
        if seq == 0 {
            return None;
        }
        self.merkle
            .generate_inclusion_proof((seq - 1) as usize, self.merkle.len())
    }

    /// Generates an append-only consistency proof between two ledger tree sizes.
    pub fn consistency_proof(&self, first_size: usize, second_size: usize) -> Option<AuditConsistencyProof> {
        self.merkle.generate_consistency_proof(first_size, second_size)
    }

    /// Mints an HMAC-signed Tree Head checkpoint anchoring the current ledger state.
    pub fn create_signed_checkpoint(&self, timestamp_ms: i64) -> SignedLedgerCheckpoint {
        let tree_size = self.merkle.len();
        let merkle_root_hex = self.merkle.root_hash_hex();
        let msg = format!(
            "checkpoint:{tree_size}:{}:{timestamp_ms}:{}:{merkle_root_hex}",
            self.last_seq, self.last_chain_hash
        );
        let checkpoint_hmac = hmac_hex(&self.signing_key, msg.as_bytes());
        SignedLedgerCheckpoint {
            tree_size,
            last_seq: self.last_seq,
            timestamp_ms,
            chain_tip_hash: self.last_chain_hash.clone(),
            merkle_root_hex,
            checkpoint_hmac,
        }
    }

    pub fn verify_checkpoint(&self, cp: &SignedLedgerCheckpoint) -> bool {
        let msg = format!(
            "checkpoint:{}:{}:{}:{}:{}",
            cp.tree_size, cp.last_seq, cp.timestamp_ms, cp.chain_tip_hash, cp.merkle_root_hex
        );
        let expected = hmac_hex(&self.signing_key, msg.as_bytes());
        constant_time_eq(cp.checkpoint_hmac.as_bytes(), expected.as_bytes())
    }

    /// Re-computes every canonical event hash, `prev_chain_hash` link, contiguous sequence number,
    /// incremental Merkle root, and HMAC signature across the entire SQLite table to detect any tampering.
    pub fn verify_full_chain(&self) -> Result<LedgerVerificationReport, AuditLedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, event_json, prev_chain_hash, event_hash, chain_hash, merkle_root, hmac_signature
             FROM guardrail_audit_ledger ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;

        let mut records = Vec::new();
        for row in rows {
            let (seq, ev_json, prev, ev_hash, ch, root, sig) = row?;
            let event: AuditEvent = serde_json::from_str(&ev_json)?;
            records.push(SealedAuditRecord {
                seq,
                event,
                prev_chain_hash: prev,
                event_hash: ev_hash,
                chain_hash: ch,
                merkle_root: root,
                hmac_signature: sig,
            });
        }

        verify_record_sequence(&records, &self.signing_key)
    }

    pub fn query(&self, filter: &AuditQueryFilter) -> Result<Vec<SealedAuditRecord>, AuditLedgerError> {
        let limit = if filter.limit == 0 { 100 } else { filter.limit };
        let min_sev = filter.min_severity.map(severity_to_ord).unwrap_or(0);
        let since = filter.since_ms.unwrap_or(i64::MIN);

        let mut stmt = self.conn.prepare(
            "SELECT seq, event_json, prev_chain_hash, event_hash, chain_hash, merkle_root, hmac_signature
             FROM guardrail_audit_ledger
             WHERE severity_ord >= ?1 AND timestamp_ms >= ?2
               AND (?3 IS NULL OR session_id = ?3)
               AND (?4 IS NULL OR kind = ?4)
             ORDER BY seq DESC LIMIT ?5",
        )?;
        let kind_str = filter.kind.map(AuditEventKind::as_str);
        let rows = stmt.query_map(
            params![min_sev, since, filter.session_id, kind_str, limit as i64],
            |r| {
                Ok((
                    r.get::<_, u64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        )?;

        let mut out = Vec::new();
        for row in rows {
            let (seq, ev_json, prev, ev_hash, ch, root, sig) = row?;
            out.push(SealedAuditRecord {
                seq,
                event: serde_json::from_str(&ev_json)?,
                prev_chain_hash: prev,
                event_hash: ev_hash,
                chain_hash: ch,
                merkle_root: root,
                hmac_signature: sig,
            });
        }
        Ok(out)
    }
}

/// Append-only JSONL file-backed cryptographic audit ledger sharing identical hash-chain & Merkle proof guarantees.
pub struct JsonlAuditLedger {
    file: File,
    path_buf: std::path::PathBuf,
    signing_key: Vec<u8>,
    merkle: MerkleAuditTree,
    last_seq: u64,
    last_chain_hash: String,
}

impl JsonlAuditLedger {
    pub fn open(path: &Path, signing_key: impl Into<Vec<u8>>) -> Result<Self, AuditLedgerError> {
        let key = signing_key.into();
        let mut merkle = MerkleAuditTree::new();
        let mut last_seq = 0u64;
        let mut last_chain_hash = GENESIS_PREV_HASH.to_string();

        if path.exists() {
            let reader = BufReader::new(File::open(path)?);
            for line in reader.lines() {
                let l = line?;
                if l.trim().is_empty() {
                    continue;
                }
                let rec: SealedAuditRecord = serde_json::from_str(&l)?;
                merkle.append_record_bytes(rec.chain_hash.as_bytes());
                last_seq = rec.seq;
                last_chain_hash = rec.chain_hash;
            }
        }

        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            file,
            path_buf: path.to_path_buf(),
            signing_key: key,
            merkle,
            last_seq,
            last_chain_hash,
        })
    }

    pub fn append(&mut self, event: AuditEvent) -> Result<SealedAuditRecord, AuditLedgerError> {
        let seq = self.last_seq + 1;
        let prev_chain_hash = self.last_chain_hash.clone();
        let event_hash = event.canonical_sha256_hex();
        let chain_hash = compute_chain_hash(seq, event.timestamp_ms, &prev_chain_hash, &event_hash);

        let mut staged_merkle = self.merkle.clone();
        staged_merkle.append_record_bytes(chain_hash.as_bytes());
        let merkle_root = staged_merkle.root_hash_hex();
        let hmac_signature =
            compute_record_hmac(&self.signing_key, seq, &chain_hash, &merkle_root);

        let rec = SealedAuditRecord {
            seq,
            event,
            prev_chain_hash,
            event_hash,
            chain_hash: chain_hash.clone(),
            merkle_root,
            hmac_signature,
        };
        let mut line = serde_json::to_string(&rec)?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.file.flush()?;

        self.merkle = staged_merkle;
        self.last_seq = seq;
        self.last_chain_hash = chain_hash;
        Ok(rec)
    }

    pub fn verify_full_chain(&self) -> Result<LedgerVerificationReport, AuditLedgerError> {
        let reader = BufReader::new(File::open(&self.path_buf)?);
        let mut records = Vec::new();
        for line in reader.lines() {
            let l = line?;
            if !l.trim().is_empty() {
                records.push(serde_json::from_str::<SealedAuditRecord>(&l)?);
            }
        }
        verify_record_sequence(&records, &self.signing_key)
    }
}

pub fn verify_record_sequence(
    records: &[SealedAuditRecord],
    signing_key: &[u8],
) -> Result<LedgerVerificationReport, AuditLedgerError> {
    let mut merkle = MerkleAuditTree::new();
    let mut expected_seq = 1u64;
    let mut expected_prev = GENESIS_PREV_HASH.to_string();

    for rec in records {
        if rec.seq != expected_seq {
            return Err(AuditLedgerError::TamperDetected {
                seq: rec.seq,
                reason: format!(
                    "sequence gap or reordering: expected #{expected_seq}, found #{}",
                    rec.seq
                ),
            });
        }
        if rec.prev_chain_hash != expected_prev {
            return Err(AuditLedgerError::TamperDetected {
                seq: rec.seq,
                reason: "broken `prev_chain_hash` pointer".to_string(),
            });
        }
        let recomputed_ev_hash = rec.event.canonical_sha256_hex();
        if rec.event_hash != recomputed_ev_hash {
            return Err(AuditLedgerError::TamperDetected {
                seq: rec.seq,
                reason: "event payload content modified after sealing".to_string(),
            });
        }
        let recomputed_chain = compute_chain_hash(
            rec.seq,
            rec.event.timestamp_ms,
            &rec.prev_chain_hash,
            &rec.event_hash,
        );
        if rec.chain_hash != recomputed_chain {
            return Err(AuditLedgerError::TamperDetected {
                seq: rec.seq,
                reason: "chain hash mismatch".to_string(),
            });
        }

        merkle.append_record_bytes(rec.chain_hash.as_bytes());
        let recomputed_root = merkle.root_hash_hex();
        if rec.merkle_root != recomputed_root {
            return Err(AuditLedgerError::TamperDetected {
                seq: rec.seq,
                reason: "Merkle tree accumulator root mismatch".to_string(),
            });
        }

        let recomputed_hmac =
            compute_record_hmac(signing_key, rec.seq, &rec.chain_hash, &rec.merkle_root);
        if !constant_time_eq(rec.hmac_signature.as_bytes(), recomputed_hmac.as_bytes()) {
            return Err(AuditLedgerError::TamperDetected {
                seq: rec.seq,
                reason: "HMAC-SHA256 authentication signature invalid".to_string(),
            });
        }

        expected_prev = rec.chain_hash.clone();
        expected_seq += 1;
    }

    Ok(LedgerVerificationReport {
        verified_records: records.len(),
        final_chain_hash: expected_prev,
        final_merkle_root: merkle.root_hash_hex(),
    })
}

fn compute_chain_hash(seq: u64, ts_ms: i64, prev_hash: &str, event_hash: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"aumn-ledger-chain-v1:");
    h.update(seq.to_be_bytes());
    h.update(ts_ms.to_be_bytes());
    h.update(prev_hash.as_bytes());
    h.update(b":");
    h.update(event_hash.as_bytes());
    encode_hex(&h.finalize())
}

fn compute_record_hmac(key: &[u8], seq: u64, chain_hash: &str, merkle_root: &str) -> String {
    let payload = format!("aumn-hmac-v1:{seq}:{chain_hash}:{merkle_root}");
    hmac_hex(key, payload.as_bytes())
}

fn hmac_hex(key: &[u8], msg: &[u8]) -> String {
    let effective = if key.is_empty() {
        b"aumn-default-empty-key".as_slice()
    } else {
        key
    };
    let mut mac =
        HmacSha256::new_from_slice(effective).expect("HMAC-SHA256 accepts keys of any length");
    mac.update(msg);
    encode_hex(&mac.finalize().into_bytes())
}

const fn severity_to_ord(sev: RiskSeverity) -> i64 {
    match sev {
        RiskSeverity::Info => 0,
        RiskSeverity::Low => 1,
        RiskSeverity::Medium => 2,
        RiskSeverity::High => 3,
        RiskSeverity::Critical => 4,
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
