use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};

use super::error::{OmniError, OmniResult};

/// SQLite persistence store backing the Cross-Channel Identity Graph, Session Handoff Table,
/// Interactive Tool-Approval Ledger, Deferred DND Digests, and Media Staging Metadata.
pub struct OmniPersistenceStore {
    conn: Mutex<Connection>,
}

impl OmniPersistenceStore {
    pub fn open_in_memory() -> OmniResult<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn: Mutex::new(conn) };
        store.initialize_schema()?;
        Ok(store)
    }

    pub fn open_file(path: impl AsRef<Path>) -> OmniResult<Self> {
        let conn = Connection::open(path)?;
        let store = Self { conn: Mutex::new(conn) };
        store.initialize_schema()?;
        Ok(store)
    }

    fn initialize_schema(&self) -> OmniResult<()> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        guard.execute_batch(
            "
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS omni_principals (
                principal_id TEXT PRIMARY KEY,
                display_name TEXT NOT NULL,
                role TEXT NOT NULL,
                timezone_iana TEXT NOT NULL DEFAULT 'UTC',
                preferred_locale TEXT,
                created_at_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS omni_account_bindings (
                platform TEXT NOT NULL,
                tenant_id TEXT NOT NULL,
                platform_user_id TEXT NOT NULL,
                principal_id TEXT NOT NULL,
                dm_container_id TEXT,
                verified_at_ms INTEGER NOT NULL,
                revoked INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (platform, tenant_id, platform_user_id),
                FOREIGN KEY (principal_id) REFERENCES omni_principals(principal_id)
            );

            CREATE INDEX IF NOT EXISTS idx_omni_bindings_principal
                ON omni_account_bindings(principal_id);

            CREATE TABLE IF NOT EXISTS omni_kv_documents (
                namespace TEXT NOT NULL,
                doc_key TEXT NOT NULL,
                json_payload TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                PRIMARY KEY (namespace, doc_key)
            );
            ",
        )?;
        Ok(())
    }

    pub fn with_conn<F, T>(&self, f: F) -> OmniResult<T>
    where
        F: FnOnce(&Connection) -> OmniResult<T>,
    {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    pub fn with_tx<F, T>(&self, f: F) -> OmniResult<T>
    where
        F: FnOnce(&rusqlite::Transaction<'_>) -> OmniResult<T>,
    {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.transaction().map_err(|e| OmniError::Storage(e.to_string()))?;
        let out = f(&tx)?;
        tx.commit().map_err(|e| OmniError::Storage(e.to_string()))?;
        Ok(out)
    }

    pub fn put_json_doc(
        &self,
        namespace: &str,
        doc_key: &str,
        value: &impl serde::Serialize,
        now_ms: i64,
    ) -> OmniResult<()> {
        let payload = serde_json::to_string(value)?;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO omni_kv_documents (namespace, doc_key, json_payload, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(namespace, doc_key) DO UPDATE SET
                    json_payload = excluded.json_payload,
                    updated_at_ms = excluded.updated_at_ms",
                params![namespace, doc_key, payload, now_ms],
            )?;
            Ok(())
        })
    }

    pub fn get_json_doc<T: serde::de::DeserializeOwned>(
        &self,
        namespace: &str,
        doc_key: &str,
    ) -> OmniResult<Option<T>> {
        self.with_conn(|conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT json_payload FROM omni_kv_documents WHERE namespace = ?1 AND doc_key = ?2",
                    params![namespace, doc_key],
                    |row| row.get(0),
                )
                .optional()?;
            match raw {
                Some(s) => Ok(Some(serde_json::from_str(&s)?)),
                None => Ok(None),
            }
        })
    }

    pub fn list_json_docs<T: serde::de::DeserializeOwned>(
        &self,
        namespace: &str,
    ) -> OmniResult<Vec<T>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT json_payload FROM omni_kv_documents WHERE namespace = ?1 ORDER BY updated_at_ms ASC",
            )?;
            let rows = stmt.query_map(params![namespace], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for r in rows {
                let raw = r?;
                out.push(serde_json::from_str(&raw)?);
            }
            Ok(out)
        })
    }

    pub fn delete_json_doc(&self, namespace: &str, doc_key: &str) -> OmniResult<bool> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "DELETE FROM omni_kv_documents WHERE namespace = ?1 AND doc_key = ?2",
                params![namespace, doc_key],
            )?;
            Ok(changed > 0)
        })
    }
}
