//! Keep admission, cleanup and publication under the destination's catalog lock.
//! The completion file is a recovery aid. The catalog decides what committed.
use super::*;

#[cfg(test)]
mod tests;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Reservation {
    operation: String,
    chats: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Receipt {
    sessions: usize,
    completed_at: String,
}

/// One reviewed archive at one destination. The same bytes reviewed again
/// after a restart identify the same operation, even after another import.
pub struct NativeRestoreRequest {
    plan: NativeBackupPlan,
    destination: Destination,
    operation: String,
}

impl NativeRestoreRequest {
    pub fn summary(&self) -> &NativeBackupSummary {
        self.plan.summary()
    }

    /// Names of the manual recovery copies in the inspected bytes.
    pub fn memory_recovery_files(&self) -> Vec<&str> {
        self.plan.memory_recovery_files()
    }

    pub fn operation_id(&self) -> &str {
        &self.operation
    }

    pub fn is_for(&self, library: &Library) -> bool {
        self.destination.matches(library)
    }
}

/// The exact home selected at the start of a restore or inspection. Named
/// profiles have a durable identity. Keep a default home open as well, so
/// removing and recreating its directory cannot recycle the observed ID.
pub struct Destination {
    root: PathBuf,
    identity: Option<String>,
    stamp: String,
    _default_home: Option<File>,
}

impl Destination {
    pub fn capture(library: &Library) -> Result<Self> {
        let (directory, stamp) = profiles::open_backup_directory(library.root())?;
        let target = Self {
            root: library.root.clone(),
            identity: library.identity.clone(),
            stamp,
            _default_home: library.identity.is_none().then_some(directory),
        };
        target.verify(library)?;
        Ok(target)
    }

    pub fn matches(&self, library: &Library) -> bool {
        self.verify(library).is_ok()
    }

    fn verify(&self, library: &Library) -> Result<()> {
        ensure!(
            self.root == library.root && self.identity == library.identity,
            "Inspect the backup again in the selected profile"
        );
        ensure!(
            fs::canonicalize(&self.root)? == self.root
                && profiles::open_backup_directory(&self.root)?.1 == self.stamp,
            "Backup destination changed during import"
        );
        Library::refuse_incomplete_deletion(&self.root)?;
        mercury_engine::profile_home::ensure_live(&self.root, self.identity.as_deref())?;
        check_directory(&self.root.join("sessions"))?;
        let recovery = self.root.join("backup-imports");
        if recovery.try_exists()? {
            check_directory(&recovery)?;
        }
        Ok(())
    }

    fn operation(&self, digest: &str) -> Result<String> {
        let scope = serde_json::to_vec(&(
            self.root.as_os_str().as_encoded_bytes(),
            &self.identity,
            &self.stamp,
            digest,
        ))?;
        Ok(format!("backup-{}", sha256(&scope)))
    }
}


fn check_directory(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)?.is_dir() && fs::canonicalize(path)? == path,
        "The backup destination must be a regular directory"
    );
    Ok(())
}

impl Library {
    /// Bind the inspected bytes to the open destination before showing the
    /// preview. Importing never reopens the archive path.
    pub fn review_native_backup(&self, path: &Path) -> Result<NativeRestoreRequest> {
        let destination = Destination::capture(self)?;
        let plan = inspect_native_backup(path)?;
        let operation = destination.operation(&plan.digest)?;
        Ok(NativeRestoreRequest {
            plan,
            destination,
            operation,
        })
    }

    /// Return the original report on a retry. An independent process reaching
    /// the same destination during admission waits on the same lock.
    pub fn restore_native_backup(
        &self,
        request: &NativeRestoreRequest,
    ) -> Result<NativeRestoreReport> {
        self.restore_at(&request.plan, &request.destination, request.operation_id())
    }

    // The unscoped API explicitly starts a new import and reports only new chats.
    pub(super) fn restore_once(&self, plan: &NativeBackupPlan) -> Result<NativeRestoreReport> {
        let destination = Destination::capture(self)?;
        self.restore_at(
            plan,
            &destination,
            &destination.operation(&new_id("backup"))?,
        )
    }

    fn restore_at(
        &self,
        plan: &NativeBackupPlan,
        destination: &Destination,
        operation: &str,
    ) -> Result<NativeRestoreReport> {
        validate(&plan.archive)?;
        destination.verify(self)?;
        let _registry = profiles::lock_named_open(self.root(), None)?;
        destination.verify(self)?;
        self.holding_catalog(|| {
            destination.verify(self)?;
            let completed = self.locked_catalog(false, |catalog| {
                Ok(catalog.restore_receipts.get(operation).cloned())
            })?;
            let receipt = match completed {
                Some(receipt) => receipt,
                None => self.restore_reserved(plan, destination, operation)?,
            };
            destination.verify(self)?;
            let recovery_directory = self.root.join("backup-imports").join(operation);
            check_directory(&recovery_directory)?;
            let marker = recovery_directory.join("complete.json");
            if !marker.try_exists()? {
                atomic_json(&marker, &receipt)?;
            }
            Ok(NativeRestoreReport {
                sessions: receipt.sessions,
                recovery_directory,
            })
        })
    }

    fn restore_reserved(
        &self,
        plan: &NativeBackupPlan,
        destination: &Destination,
        operation: &str,
    ) -> Result<Receipt> {
        self.locked_catalog(true, |catalog| {
            self.reserve_restore(catalog, plan, operation)
        })?;
        let result = self.commit_restore(destination, operation, |catalog, pending| {
            let recovery = self.recovery_copy(plan, operation)?;
            self.restore_chats(plan, catalog, &pending.chats, &recovery)
        });
        if let Err(error) = &result {
            // Never clean up through a path that has changed owners.
            destination.verify(self)?;
            self.locked_catalog(true, |catalog| self.discard_unfinished_restore(catalog))
                .with_context(|| format!("Could not clean up failed restore: {error:#}"))?;
        }
        result
    }

    fn commit_restore(
        &self,
        destination: &Destination,
        operation: &str,
        stage: impl FnOnce(&mut Catalog, &Reservation) -> Result<usize>,
    ) -> Result<Receipt> {
        self.locked_catalog(true, |catalog| {
            let pending = catalog
                .pending_restore
                .take()
                .context("Missing backup reservation")?;
            ensure!(pending.operation == operation, "Backup reservation changed");
            let sessions = stage(catalog, &pending)?;
            let receipt = Receipt {
                sessions,
                completed_at: now(),
            };
            catalog
                .restore_receipts
                .insert(operation.to_owned(), receipt.clone());
            destination.verify(self)?;
            Ok(receipt)
        })
    }

    fn reserve_restore(
        &self,
        catalog: &mut Catalog,
        plan: &NativeBackupPlan,
        operation: &str,
    ) -> Result<()> {
        self.discard_unfinished_restore(catalog)?;
        ensure!(
            !self
                .root
                .join("backup-imports")
                .join(operation)
                .try_exists()?,
            "Backup recovery files already exist"
        );
        // A retry of a restore whose chats were already added (say, its completion marker could
        // not be written) adds no second copy: each restored chat names its archive and original.
        let done: HashSet<String> = catalog
            .sessions
            .iter()
            .filter_map(|record| {
                fs::read(
                    self.root
                        .join("sessions")
                        .join(&record.id)
                        .join("backup-source.json"),
                )
                .ok()
            })
            .filter_map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .filter(|source| source["archive_sha256"] == plan.digest.as_str())
            .filter_map(|source| source["original_session_id"].as_str().map(str::to_owned))
            .collect();
        let mut chats = BTreeMap::new();
        for saved in &plan.archive.sessions {
            if done.contains(&saved.record.id) {
                continue;
            }
            let id = new_id("chat");
            ensure!(
                !self.root.join("sessions").join(&id).try_exists()?,
                "Import directory already exists"
            );
            chats.insert(saved.record.id.clone(), id);
        }
        catalog.pending_restore = Some(Reservation {
            operation: operation.to_owned(),
            chats,
        });
        Ok(())
    }

    /// Reservations precede every mkdir. Refuse a malformed reservation before
    /// touching any directory, including a chat temporarily hidden from the list.
    fn discard_unfinished_restore(&self, catalog: &mut Catalog) -> Result<()> {
        let Some(pending) = catalog.pending_restore.take() else {
            return Ok(());
        };
        ensure!(
            pending
                .operation
                .strip_prefix("backup-")
                .is_some_and(hex_digest)
                && !catalog.restore_receipts.contains_key(&pending.operation),
            "Invalid unfinished backup operation"
        );
        let recovery = self.root.join("backup-imports").join(&pending.operation);
        if recovery.try_exists()? {
            check_directory(&recovery)?;
            ensure!(
                !recovery.join("complete.json").try_exists()?,
                "Preserving completed backup files"
            );
        }
        let sessions: HashSet<_> = catalog
            .sessions
            .iter()
            .chain(catalog.unavailable.iter().map(|(_, record)| record))
            .map(|record| &record.id)
            .collect();
        for id in pending.chats.values() {
            ensure!(
                safe_id(id) && id.starts_with("chat-") && !sessions.contains(id),
                "Invalid unfinished backup chat"
            );
            let path = self.root.join("sessions").join(id);
            if path.try_exists()? {
                check_directory(&path)?;
            }
        }
        for id in pending.chats.values() {
            let path = self.root.join("sessions").join(id);
            mercury_engine::delete_conversation(&path)?;
            if path.try_exists()? {
                fs::remove_dir_all(path)?;
            }
        }
        if recovery.try_exists()? {
            fs::remove_dir_all(recovery)?;
        }
        Ok(())
    }
}
