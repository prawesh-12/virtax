//! Improvements: shared layers that give a faster version of a function to
//! every machine that was forked from the same parent. The records are in the
//! folder `kinship`, next to the worker's `held.json`. They say which layers
//! belong above which parent.
//!
//! The worker applies them to each machine. A running machine is updated at the
//! next check, and any other machine when its memory is created. A machine
//! never waits for an improvement. If a layer is not available, the machine
//! runs without the improvement, and the log says so.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::Context;
use kinship_plan::plan::{Improvement, Step, needs, steps, wanted};
use kinship_plan::record::{Record, WITHDRAWN};

use super::{Hand, Shared, durable, lock};
use crate::cluster::Cluster;
use crate::memory::{Made, Memory};
use crate::names::{MachineId, MemoryLayerName, RegionName};
use crate::state::Region;
use crate::vmm::Processes;

pub(super) fn directory(held: &Path) -> PathBuf {
    held.with_file_name("kinship")
}

/// The state of the records folder before a pass read the records.
pub(super) struct Records {
    directory: PathBuf,
    seen: [Option<SystemTime>; 2],
}

impl Records {
    pub(super) fn now(held: &Path) -> Self {
        let directory = directory(held);
        let seen = Self::written(&directory);
        Self { directory, seen }
    }

    fn written(directory: &Path) -> [Option<SystemTime>; 2] {
        [directory.to_owned(), directory.join(WITHDRAWN)]
            .map(|directory| std::fs::metadata(directory).and_then(|found| found.modified()).ok())
    }

    /// Whether a record was written, removed, or withdrawn since then.
    pub(super) fn are_changed(&self) -> bool {
        Self::written(&self.directory) != self.seen
    }

    /// Waits until a record is written or removed, so that a change takes
    /// effect before the next regular check of the machines.
    pub(super) async fn changed(&self) {
        while !self.are_changed() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// All layers that the improvements need: each parent, and the layers above it.
pub(super) fn layers(improvements: &[Improvement]) -> BTreeSet<MemoryLayerName> {
    improvements
        .iter()
        .flat_map(|one| one.layers.iter().chain([&one.parent]))
        .map(|layer| MemoryLayerName::from(layer.as_str()))
        .collect()
}

fn as_text(layers: &[MemoryLayerName]) -> Vec<String> {
    layers.iter().map(ToString::to_string).collect()
}

fn step(memory: &dyn Memory, region: &RegionName, step: &Step) -> anyhow::Result<(Made, u32)> {
    match step {
        Step::Insert { layer, above } => {
            memory.insert(region, &layer.as_str().into(), &above.as_str().into())
        }
        Step::TakeOut { layer } => memory.take_out(region, &layer.as_str().into()),
    }
}

/// Adapts `record` to this server. If the CPU lacks a feature that the code
/// needs, the improvement counts as withdrawn here. A machine that moves to
/// this server then loses the door before it runs.
fn as_this_server_can(record: Record) -> Improvement {
    let lacks = record.lacks(kinship_plan::record::processor()).join(", ");
    if lacks.is_empty() || record.share == 0 {
        return record.into();
    }
    static TOLD: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    if lock(&TOLD).insert(record.id.clone()) {
        tracing::warn!(improvement = %record.id, lacks, "this server's CPU cannot run the improvement, so no machine here gets it");
    }
    Record { share: 0, ..record }.into()
}

impl<C: Cluster, P: Processes> Shared<C, P> {
    pub(super) fn improvements(&self) -> Vec<Improvement> {
        let directory = directory(&self.parts.paths.held);
        match kinship_plan::record::all(&directory) {
            Ok((records, bad)) => {
                for why in bad {
                    tracing::warn!("the record of an improvement is skipped: {why}");
                }
                records.into_iter().map(as_this_server_can).collect()
            }
            Err(error) => {
                tracing::warn!(directory = %directory.display(), "the records of improvements cannot be read: {error}");
                Vec::new()
            }
        }
    }

    /// The `improvements` that can be applied now. An improvement with an
    /// unavailable layer counts as withdrawn. For a `running` machine, a layer
    /// is available if this host's module has it or if the pool has all of it.
    /// For a machine whose memory is being created, only the pool counts.
    /// Otherwise the machine would have to wait until the layer is saved. It
    /// gets the improvement at its first check instead.
    fn at_hand(&self, improvements: Vec<Improvement>, running: bool) -> Vec<Improvement> {
        let there = |layer: &String| {
            let layer = MemoryLayerName::from(layer.as_str());
            (running && self.parts.memory.held(&layer).is_ok())
                || self
                    .parts
                    .cluster
                    .memory_layer(&layer)
                    .is_some_and(|found| found.whole)
        };
        let all = improvements.clone();
        improvements
            .into_iter()
            .map(|one| {
                if one.share == 0 || needs(&one, &all).all(there) {
                    return one;
                }
                if running {
                    tracing::warn!(improvement = %one.id, "a layer of the improvement is not available, so machines run without it");
                }
                Improvement { share: 0, ..one }
            })
            .collect()
    }

    /// Adds the layers of the improvements that machine `id` should have to
    /// `regions`, before its memory is created.
    pub(super) fn improved(&self, id: &MachineId, regions: Vec<Region>) -> Vec<Region> {
        let improvements = self.at_hand(self.improvements(), false);
        if improvements.is_empty() {
            return regions;
        }
        regions
            .into_iter()
            .map(|region| Region {
                layers: wanted(&as_text(&region.layers), &id.0, &improvements)
                    .iter()
                    .map(|layer| MemoryLayerName::from(layer.as_str()))
                    .collect(),
                ..region
            })
            .collect()
    }
}

impl<C: Cluster, P: Processes> Hand<C, P> {
    /// Inserts the improvements that a running machine should have, and removes
    /// the ones it should not have. A failure is logged and tried again at the
    /// machine's next check.
    pub(super) async fn improve(&mut self, id: &MachineId) {
        if let Err(error) = self.improve_regions(id).await {
            tracing::warn!(%id, "the improvements of this machine could not be updated: {error:#}");
        }
    }

    /// Saves the worker's state, as `keep_held` does, and keeps updating the
    /// improvements of `id` while the disk is writing.
    pub(super) async fn keep_held_and_improve(&mut self, id: &MachineId) {
        let shared = std::sync::Arc::clone(&self.shared);
        let mut keeping = tokio::task::spawn_blocking(move || shared.keep_held(durable::Keeping::Synced));
        loop {
            let records = Records::now(&self.parts.paths.held);
            self.improve(id).await;
            tokio::select! {
                kept = &mut keeping => {
                    if let Err(error) = kept {
                        tracing::error!(%id, "the worker's state could not be saved: {error}");
                    }
                    return;
                }
                () = records.changed() => {}
            }
        }
    }

    async fn improve_regions(&mut self, id: &MachineId) -> anyhow::Result<()> {
        let improvements = self.improvements();
        if improvements.is_empty() {
            return Ok(());
        }
        let improvements = self.at_hand(improvements, true);
        let regions = lock(&self.held)
            .0
            .get(id)
            .map(|held| held.regions.clone())
            .unwrap_or_default();
        for region in regions {
            let under = as_text(&region.under);
            for one in steps(&under, &wanted(&under, &id.0, &improvements)) {
                if let Step::Insert { layer, .. } = &one {
                    let layer = MemoryLayerName::from(layer.as_str());
                    // After a restart of this server, only the pool has the
                    // layer.
                    if self.parts.memory.held(&layer).is_err() {
                        self.bring(None, &[layer]).await?;
                    }
                }
                let (name, asked) = (region.name.clone(), one.clone());
                let (made, hidden) = self
                    .with_memory(move |memory| step(memory, &name, &asked))
                    .await
                    .with_context(|| format!("{one:?} on region {}", region.name))?;
                if let Some(held) = lock(&self.held).0.get_mut(id) {
                    for found in held.regions.iter_mut().filter(|found| found.name == region.name) {
                        found.under.clone_from(&made.under);
                    }
                }
                // Do not wait for the write, because a slow disk must not delay
                // the next withdrawal. If the worker restarts before the write
                // is done, it asks the host module for the current state.
                let shared = std::sync::Arc::clone(&self.shared);
                drop(tokio::task::spawn_blocking(move || shared.keep_held(durable::Keeping::Synced)));
                tracing::info!(%id, region = %region.name, ?one, hidden, "the machine's layers are changed as it runs");
            }
        }
        Ok(())
    }
}
