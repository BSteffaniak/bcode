//! Read-only subscriptions to a run's commit line.
//!
//! A [`RunWatch`] yields a run's commits in sequence order, without gaps, and keeps a view of
//! the run built only from the commits it yielded, so the view and the stream always agree.
//! Watchers hold only a [`StorageReader`]; they never write.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use bcode_workflow_models::{
    Commit, CommitAuthor, CommitRecord, DocumentId, DocumentRecord, RunGraph, RunId, RunStatus,
    TaskId, TaskRecord, TaskTree, Workflow,
};
use tokio::sync::watch;

use crate::error::StorageError;
use crate::projection;
use crate::storage::StorageReader;

const PAGE: usize = 128;

/// A run's state as of the last commit a watch yielded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunView {
    /// The last applied commit.
    pub seq: u64,
    /// The run's status.
    pub status: Option<RunStatus>,
    /// Tasks by identity.
    pub tasks: BTreeMap<TaskId, TaskRecord>,
    /// Documents by address.
    pub documents: BTreeMap<DocumentId, DocumentRecord>,
}

impl RunView {
    /// Apply one commit.
    pub fn apply(&mut self, commit: &Commit) {
        self.seq = commit.seq;
        if commit.author == CommitAuthor::Admission {
            self.status = Some(RunStatus::Active);
        }
        for record in &commit.records {
            match record {
                CommitRecord::Task(task) => {
                    self.tasks.insert(task.id, task.clone());
                }
                CommitRecord::Document(document) => {
                    self.documents.insert(document.id.clone(), document.clone());
                }
                CommitRecord::RunStatus { status } => self.status = Some(*status),
                _ => {}
            }
        }
    }
}

/// A read-only subscription to one run's commits.
#[derive(Debug)]
pub struct RunWatch {
    reader: Arc<dyn StorageReader>,
    run: RunId,
    after: u64,
    buffer: VecDeque<Commit>,
    announcements: Option<watch::Receiver<u64>>,
    poll: Duration,
    view: RunView,
    /// The run's definition, read once its root task is in view, for the graph's outline.
    definition: Option<Workflow>,
}

impl RunWatch {
    /// Watch `run`'s commits with `seq > after`. `announcements` wakes the watch when a local
    /// engine commits; storage is also polled every `poll` for commits by other engines.
    ///
    /// The view reflects only commits the watch yielded, so a full view needs `after == 0`.
    #[must_use]
    pub fn new(
        reader: Arc<dyn StorageReader>,
        run: RunId,
        after: u64,
        announcements: Option<watch::Receiver<u64>>,
        poll: Duration,
    ) -> Self {
        Self {
            reader,
            run,
            after,
            buffer: VecDeque::new(),
            announcements,
            poll,
            view: RunView::default(),
            definition: None,
        }
    }

    /// The view as of the last yielded commit.
    #[must_use]
    pub const fn view(&self) -> &RunView {
        &self.view
    }

    /// The run graph as of the last yielded commit: live task nodes with the steps that have
    /// not started outlined around them, as [`projection::run_graph_with_definition`] builds it.
    #[must_use]
    pub fn graph(&self) -> RunGraph {
        let tasks: Vec<TaskRecord> = self.view.tasks.values().cloned().collect();
        let documents: Vec<DocumentRecord> = self.view.documents.values().cloned().collect();
        projection::run_graph_with_definition(
            &self.run,
            self.view.seq,
            &tasks,
            &documents,
            self.definition.as_ref(),
        )
    }

    /// Read the run's definition once the root task, which names it, is in view.
    async fn load_definition(&mut self) -> Result<(), StorageError> {
        if self.definition.is_some() {
            return Ok(());
        }
        let Some(reference) = self
            .view
            .tasks
            .values()
            .find(|task| task.owner.is_none())
            .and_then(|root| root.definition.clone())
        else {
            return Ok(());
        };
        self.definition = self.reader.definition(&reference).await?;
        Ok(())
    }

    /// The task tree as of the last yielded commit.
    #[must_use]
    pub fn tree(&self) -> TaskTree {
        let tasks: Vec<TaskRecord> = self.view.tasks.values().cloned().collect();
        projection::task_tree(&self.run, self.view.seq, &tasks)
    }

    /// The next commit if one is stored, without waiting.
    ///
    /// # Errors
    ///
    /// * [`StorageError`] when reading fails. If it is the definition that cannot be read,
    ///   the commit is already applied to [`Self::view`] and is not returned again.
    pub async fn try_next(&mut self) -> Result<Option<Commit>, StorageError> {
        if self.buffer.is_empty() {
            let page = self.reader.commits(&self.run, self.after, PAGE).await?;
            self.buffer.extend(page);
        }
        let commit = self.buffer.pop_front().inspect(|commit| {
            self.after = commit.seq;
            self.view.apply(commit);
        });
        if commit.is_some() {
            self.load_definition().await?;
        }
        Ok(commit)
    }

    /// The next commit, waiting for one to be stored.
    ///
    /// # Errors
    ///
    /// * [`StorageError`] when reading fails.
    pub async fn next(&mut self) -> Result<Commit, StorageError> {
        loop {
            if let Some(commit) = self.try_next().await? {
                return Ok(commit);
            }
            let poll = tokio::time::sleep(self.poll);
            match &mut self.announcements {
                Some(announcements) => {
                    tokio::select! {
                        changed = announcements.changed() => {
                            if changed.is_err() {
                                self.announcements = None;
                            }
                        }
                        () = poll => {}
                    }
                }
                None => poll.await,
            }
        }
    }

    /// Yield every stored commit now available, returning how many were applied.
    ///
    /// # Errors
    ///
    /// * [`StorageError`] when reading fails.
    pub async fn catch_up(&mut self) -> Result<usize, StorageError> {
        let mut applied = 0;
        while self.try_next().await?.is_some() {
            applied += 1;
        }
        Ok(applied)
    }
}
