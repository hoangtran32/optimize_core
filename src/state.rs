use crate::win_api;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedMode {
    Nap,
    #[serde(alias = "freeze")]
    DeepNap,
}

impl std::fmt::Display for ManagedMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManagedMode::Nap => write!(f, "nap"),
            ManagedMode::DeepNap => write!(f, "deep_nap"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManagedEntry {
    pub pid: u32,
    pub exe_name: String,
    pub creation_time: u64,
    pub original_priority: u32,
    pub mode: ManagedMode,
    pub working_set_before: u64,
    pub managed_since_unix: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct JournalFile {
    entries: HashMap<u32, ManagedEntry>,
}

#[derive(Debug, Default)]
pub struct RecoverSummary {
    pub total: usize,
    pub restored: usize,
    pub skipped_reused_pid: usize,
    pub skipped_exited: usize,
    pub errors: Vec<String>,
}

/// Checks whether a live process creation timestamp matches the recorded journal entry.
pub fn creation_time_matches(expected: u64, actual: Option<u64>) -> bool {
    match actual {
        Some(ct) => ct == expected && expected != 0,
        None => false,
    }
}

/// Restores a single managed process entry back to normal execution/priority.
pub fn restore_entry_now(entry: &ManagedEntry) -> Result<()> {
    win_api::restore_soft_nap(entry.pid, entry.original_priority)
}

/// Persists currently napped/frozen PIDs on disk so a watchdog or manual `recover` can restore them.
pub struct StateJournal {
    path: PathBuf,
    entries: HashMap<u32, ManagedEntry>,
}

impl StateJournal {
    pub fn load_or_new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = Self::read_entries(&path).unwrap_or_default();
        Self { path, entries }
    }

    fn read_entries(path: &Path) -> Result<HashMap<u32, ManagedEntry>> {
        if !path.exists() {
            return Ok(HashMap::new());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read journal {}", path.display()))?;
        if raw.trim().is_empty() {
            return Ok(HashMap::new());
        }
        let parsed: JournalFile = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse journal {}", path.display()))?;
        Ok(parsed.entries)
    }

    pub fn persist(&self) -> Result<()> {
        if self.entries.is_empty() {
            if self.path.exists() {
                let _ = fs::remove_file(&self.path);
            }
            return Ok(());
        }

        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let payload = JournalFile {
            entries: self.entries.clone(),
        };
        let json = serde_json::to_string_pretty(&payload)?;
        let tmp_path = self.path.with_extension("json.tmp");
        fs::write(&tmp_path, json)?;
        fs::rename(&tmp_path, &self.path)?;
        Ok(())
    }

    pub fn insert_deferred(&mut self, entry: ManagedEntry) {
        self.entries.insert(entry.pid, entry);
    }

    pub fn insert(&mut self, entry: ManagedEntry) -> Result<()> {
        self.insert_deferred(entry);
        self.persist()
    }

    pub fn remove_deferred(&mut self, pid: u32) -> Option<ManagedEntry> {
        self.entries.remove(&pid)
    }

    pub fn remove(&mut self, pid: u32) -> Option<ManagedEntry> {
        let removed = self.remove_deferred(pid);
        if removed.is_some() {
            let _ = self.persist();
        }
        removed
    }

    pub fn contains(&self, pid: u32) -> bool {
        self.entries.contains_key(&pid)
    }

    pub fn entries(&self) -> &HashMap<u32, ManagedEntry> {
        &self.entries
    }
}

/// Reads the journal file from disk and safely restores all matching live processes, then clears the journal.
pub fn recover_from_journal(path: &Path) -> RecoverSummary {
    let mut summary = RecoverSummary::default();
    let entries = match StateJournal::read_entries(path) {
        Ok(e) => e,
        Err(err) => {
            summary.errors.push(err.to_string());
            return summary;
        }
    };

    summary.total = entries.len();
    for entry in entries.values() {
        let actual_ct = win_api::get_process_creation_time(entry.pid);
        match actual_ct {
            None => {
                summary.skipped_exited += 1;
            }
            Some(ct) if !creation_time_matches(entry.creation_time, Some(ct)) => {
                summary.skipped_reused_pid += 1;
            }
            Some(_) => match restore_entry_now(entry) {
                Ok(()) => summary.restored += 1,
                Err(err) => summary
                    .errors
                    .push(format!("PID {} ({}): {err}", entry.pid, entry.exe_name)),
            },
        }
    }

    if path.exists() {
        let _ = fs::remove_file(path);
    }

    summary
}

/// Runtime manager that automatically restores all managed processes on Drop (normal exit or panic).
pub struct RuntimeManager {
    journal: StateJournal,
}

impl RuntimeManager {
    pub fn new(state_path: impl Into<PathBuf>) -> Self {
        Self {
            journal: StateJournal::load_or_new(state_path),
        }
    }

    pub fn is_managed(&self, pid: u32) -> bool {
        self.journal.contains(pid)
    }

    pub fn entries(&self) -> &HashMap<u32, ManagedEntry> {
        self.journal.entries()
    }

    pub fn record(&mut self, entry: ManagedEntry) -> Result<()> {
        self.journal.insert(entry)
    }

    pub fn record_deferred(&mut self, entry: ManagedEntry) {
        self.journal.insert_deferred(entry);
    }

    pub fn flush(&self) -> Result<()> {
        self.journal.persist()
    }

    /// Restore a specific PID if it is currently managed and still matches its creation time.
    pub fn restore_pid(&mut self, pid: u32) -> Result<Option<ManagedEntry>> {
        let Some(entry) = self.journal.remove(pid) else {
            return Ok(None);
        };
        let actual_ct = win_api::get_process_creation_time(pid);
        if creation_time_matches(entry.creation_time, actual_ct) {
            restore_entry_now(&entry)?;
        }
        Ok(Some(entry))
    }

    /// Restore every managed PID belonging to the given executable name (case-insensitive).
    pub fn restore_by_exe(&mut self, exe_name: &str) -> Vec<(ManagedEntry, Result<()>)> {
        let target_lower = exe_name.to_ascii_lowercase();
        let pids: Vec<u32> = self
            .journal
            .entries()
            .values()
            .filter(|e| e.exe_name.to_ascii_lowercase() == target_lower)
            .map(|e| e.pid)
            .collect();

        let mut results = Vec::new();
        for pid in pids {
            if let Some(entry) = self.journal.remove_deferred(pid) {
                let actual_ct = win_api::get_process_creation_time(pid);
                let res = if creation_time_matches(entry.creation_time, actual_ct) {
                    restore_entry_now(&entry)
                } else {
                    Ok(())
                };
                results.push((entry, res));
            }
        }
        if !results.is_empty() {
            let _ = self.journal.persist();
        }
        results
    }

    /// Restore all currently managed processes and clear the journal in a single disk flush.
    pub fn restore_all(&mut self) -> Vec<(ManagedEntry, Result<()>)> {
        let pids: Vec<u32> = self.journal.entries().keys().copied().collect();
        let mut results = Vec::new();
        for pid in pids {
            if let Some(entry) = self.journal.remove_deferred(pid) {
                let actual_ct = win_api::get_process_creation_time(pid);
                let res = if creation_time_matches(entry.creation_time, actual_ct) {
                    restore_entry_now(&entry)
                } else {
                    Ok(())
                };
                results.push((entry, res));
            }
        }
        let _ = self.journal.persist();
        results
    }
}

impl Drop for RuntimeManager {
    fn drop(&mut self) {
        if !self.journal.entries().is_empty() {
            let _ = self.restore_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_round_trip_and_cleanup() {
        let unique = format!(
            "optimize_core_test_journal_{}_{}.json",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let path = std::env::temp_dir().join(unique);

        let mut journal = StateJournal::load_or_new(&path);
        let entry = ManagedEntry {
            pid: 999_991,
            exe_name: "notepad.exe".to_string(),
            creation_time: 123_456_789,
            original_priority: 32,
            mode: ManagedMode::DeepNap,
            working_set_before: 10_485_760,
            managed_since_unix: 1_700_000_000,
        };
        journal.insert(entry.clone()).expect("insert should persist");
        assert!(path.exists());

        let reloaded = StateJournal::load_or_new(&path);
        assert_eq!(reloaded.entries().get(&999_991), Some(&entry));

        let mut journal2 = reloaded;
        assert!(journal2.remove(999_991).is_some());
        assert!(!path.exists(), "empty journal file should be removed");
    }

    #[test]
    fn creation_time_guard_rejects_mismatch_or_zero() {
        assert!(creation_time_matches(1000, Some(1000)));
        assert!(!creation_time_matches(1000, Some(1001)));
        assert!(!creation_time_matches(1000, None));
        assert!(!creation_time_matches(0, Some(0)));
    }

    #[test]
    fn recover_handles_missing_and_nonexistent_pids() {
        let unique = format!(
            "optimize_core_test_recover_{}.json",
            std::process::id()
        );
        let path = std::env::temp_dir().join(unique);

        // Missing file -> empty summary
        let empty = recover_from_journal(&path);
        assert_eq!(empty.total, 0);
        assert!(empty.errors.is_empty());

        // Nonexistent PID -> counted as exited, file cleaned up
        let mut journal = StateJournal::load_or_new(&path);
        journal
            .insert(ManagedEntry {
                pid: u32::MAX - 1,
                exe_name: "ghost.exe".to_string(),
                creation_time: 999,
                original_priority: 32,
                mode: ManagedMode::Nap,
                working_set_before: 0,
                managed_since_unix: 0,
            })
            .unwrap();

        let summary = recover_from_journal(&path);
        assert_eq!(summary.total, 1);
        assert_eq!(summary.skipped_exited, 1);
        assert_eq!(summary.restored, 0);
        assert!(!path.exists());
    }
}
