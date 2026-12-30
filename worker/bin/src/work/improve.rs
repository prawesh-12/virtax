//! Improvements: shared layers that give every relative of a machine a better
//! version of a function. The records in the folder `kinship`, beside the
//! file of what the worker holds, say which layers are wanted above which.
//! The worker brings each machine there: a running one on its next look, any
//! other as its memory is made. A machine never waits for an improvement: one
//! whose layers cannot be had is left out and told in the log.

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

/// The folder of the records as it was before a pass read them.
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

    /// Whether a record was kept, removed or withdrawn since.
    pub(super) fn are_changed(&self) -> bool {
        Self::written(&self.directory) != self.seen
    }

    /// Waits until a record is kept or removed, so that an improvement does
    /// not wait for the machines' next look.
    pub(super) async fn changed(&self) {
        while !self.are_changed() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// The layers the improvements need: each parent and what lies above it.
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

/// `record` as it is wanted here: a server whose processor lacks what the code
/// needs has it withdrawn, so that a machine that comes with it loses its
/// door before it runs.
fn as_this_server_can(record: Record) -> Improvement {
    let lacks = record.lacks(kinship_plan::record::processor()).join(", ");
    if lacks.is_empty() || record.share == 0 {
        return record.into();
    }
    static TOLD: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    if lock(&TOLD).insert(record.id.clone()) {
        tracing::warn!(improvement = %record.id, lacks, "this server's processor cannot run it: no machine here gets it");
    }
    Record { share: 0, ..record }.into()
}

impl<C: Cluster, P: Processes> Shared<C, P> {
    pub(super) fn improvements(&self) -> Vec<Improvement> {
        let directory = directory(&self.parts.paths.held);
        match kinship_plan::record::all(&directory) {
            Ok((records, bad)) => {
                for why in bad {
                    tracing::warn!("a record of an improvement is left out: {why}");
                }
                records.into_iter().map(as_this_server_can).collect()
            }
            Err(error) => {
                tracing::warn!(directory = %directory.display(), "the records of improvements are not read: {error}");
                Vec::new()
            }
        }
    }

    /// `improvements` as they can be given now: one with a layer that is not
    /// to be had counts as withdrawn. A `running` machine is given what this
    /// host's module has or the pool has whole. One whose memory is made now
    /// only the latter: it would wait for the rest to be saved, and gets it
    /// at its first look.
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
                    tracing::warn!(improvement = %one.id, "a layer of it is not to be had: machines go on without it");
                }
                Improvement { share: 0, ..one }
            })
            .collect()
    }

    /// `regions` as they are to be made for `id`: with the layers of the
    /// improvements it should have.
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
    /// Gives a machine that runs here the improvements it should have, and
    /// takes out those it should not. A failure is told and tried again at
    /// the machine's next look.
    pub(super) async fn improve(&mut self, id: &MachineId) {
        if let Err(error) = self.improve_regions(id).await {
            tracing::warn!(%id, "its improvements are not as wanted: {error:#}");
        }
    }

    /// Keeps what this worker holds, as `keep_held` does, and gives and takes
    /// improvements of `id` while the disk takes its time.
    pub(super) async fn keep_held_and_improve(&mut self, id: &MachineId) {
        let shared = std::sync::Arc::clone(&self.shared);
        let mut keeping = tokio::task::spawn_blocking(move || shared.keep_held(durable::Keeping::Synced));
        loop {
            let records = Records::now(&self.parts.paths.held);
            self.improve(id).await;
            tokio::select! {
                kept = &mut keeping => {
                    if let Err(error) = kept {
                        tracing::error!(%id, "what the worker holds is not kept: {error}");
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
                    // After this server started again, only the pool has it.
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
                // Not waited for: a slow disk must not hold up the next
                // withdrawal. A start of this worker asks the host module.
                let shared = std::sync::Arc::clone(&self.shared);
                drop(tokio::task::spawn_blocking(move || shared.keep_held(durable::Keeping::Synced)));
                tracing::info!(%id, region = %region.name, ?one, hidden, "the machine's layers are changed as it runs");
            }
        }
        Ok(())
    }
}
