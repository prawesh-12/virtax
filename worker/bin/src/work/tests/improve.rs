use super::*;
use crate::work::improve;
use kinship_plan::record::{Function, Record, keep};

const NAME: &str = "faster-1";

fn record(parent: &MemoryLayerName, share: u8) -> Record {
    Record {
        id: NAME.into(),
        function: Function {
            file: "/usr/lib/libz.so.1".into(),
            name: "adler32_z".into(),
            build_id: "ab12".into(),
        },
        parent: parent.to_string(),
        size: 64 * MIB,
        layers: vec!["faster-1.code".into(), "faster-1.door".into()],
        share,
        order: 1,
        rests_on: Vec::new(),
        replaces: None,
        edits: Vec::new(),
        stones: Vec::new(),
        needs: Vec::new(),
        author: "a test".into(),
    }
}

fn wish(bench: &Bench, record: &Record) {
    keep(&improve::directory(&bench.shared.parts.paths.held), record).unwrap();
}

/// The improvement's layers are in the host module, as the tool leaves them.
fn made(bench: &Bench, record: &Record) {
    let mut module = bench.memory.0.lock().unwrap();
    for layer in &record.layers {
        module.layers.insert(layer.as_str().into());
    }
}

async fn go(bench: &Bench, name: &str, phase: Phase) {
    want(
        &bench.local,
        Want::Want {
            machine: name.into(),
            phase,
        },
    )
    .await;
    want(&bench.local, phase_of(name, phase)).await;
}

/// The layers of the machine's memory as the cluster has them.
fn known(bench: &Bench, name: &str) -> Vec<String> {
    bench.local.state().machines[&MachineId::from(name)].regions[0]
        .layers
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// Waits until the cluster has what `right` says of the machine's layers.
async fn until(bench: &Bench, name: &str, what: &str, right: impl Fn(&[String]) -> bool) {
    let done = tokio::time::timeout(Duration::from_secs(20), async {
        while !right(&known(bench, name)) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(done.is_ok(), "{what}: {:?}", known(bench, name));
}

fn has(layers: &[String], record: &Record) -> bool {
    layers
        .windows(3)
        .filter(|run| run[0] == record.parent && run[1..] == record.layers[..])
        .count()
        == 1
        && layers.iter().filter(|one| record.layers.contains(one)).count() == 2
}

/// Withdrawn: the door is out, and the code stays, as a thread may be in it.
fn has_code_only(layers: &[String], record: &Record) -> bool {
    layers.contains(&record.layers[0]) && !layers.contains(&record.layers[1])
}

fn has_none(layers: &[String], record: &Record) -> bool {
    !layers.iter().any(|one| record.layers.contains(one))
}

/// A machine that has been asleep once, so that a shared layer lies under it,
/// and an improvement of that layer.
async fn improvable(bench: &Bench, name: &str, address: &str) -> Record {
    bench.create(name, address).await;
    want(&bench.local, phase_of(name, Phase::Running)).await;
    go(bench, name, Phase::Hibernated).await;
    go(bench, name, Phase::Running).await;
    let parent = bench.local.state().machines[&MachineId::from(name)].regions[0].layers[0].clone();
    let record = record(&parent, 100);
    made(bench, &record);
    record
}

#[tokio::test]
async fn a_running_machine_is_given_an_improvement_and_the_pool_has_its_layers() {
    let bench = Bench::new().await;
    let record = improvable(&bench, "m-faster", "10.64.0.3").await;
    let region = bench.local.state().machines[&MachineId::from("m-faster")].regions[0].at;
    wish(&bench, &record);
    until(&bench, "m-faster", "the improvement is under it", |layers| has(layers, &record)).await;
    assert_eq!(bench.phase("m-faster"), Phase::Running);
    let now = bench.local.state().machines[&MachineId::from("m-faster")].regions[0].at;
    assert_eq!(now, region, "its memory is the one it had");
    // The cluster has them beside the parent before the pool has them whole.
    until(&bench, "m-faster", "its layers are in the pool", |_| {
        let state = bench.local.state();
        record.layers.iter().all(|layer| state.memory[&MemoryLayerName::from(layer.as_str())].whole)
    })
    .await;
    bench.end().await;
}

#[tokio::test]
async fn a_machine_asleep_meanwhile_wakes_with_the_improvement_and_keeps_it_once() {
    let bench = Bench::new().await;
    let record = improvable(&bench, "m-asleep", "10.64.0.4").await;
    go(&bench, "m-asleep", Phase::Hibernated).await;
    wish(&bench, &record);
    go(&bench, "m-asleep", Phase::Running).await;
    until(&bench, "m-asleep", "it woke with the improvement", |layers| has(layers, &record)).await;
    go(&bench, "m-asleep", Phase::Hibernated).await;
    go(&bench, "m-asleep", Phase::Running).await;
    until(&bench, "m-asleep", "it has it once after another sleep", |layers| has(layers, &record)).await;
    bench.end().await;
}

#[tokio::test]
async fn a_withdrawn_improvement_loses_its_door_and_can_be_given_again() {
    let bench = Bench::new().await;
    let mut record = improvable(&bench, "m-back", "10.64.0.5").await;
    for share in [100, 0, 100, 0] {
        record.share = share;
        wish(&bench, &record);
        until(&bench, "m-back", &format!("at {share} of 100"), |layers| match share {
            0 => has_code_only(layers, &record),
            _ => has(layers, &record),
        })
        .await;
    }
    assert_eq!(bench.phase("m-back"), Phase::Running);
    bench.end().await;
}

#[tokio::test]
async fn an_improvement_that_only_the_pool_has_is_brought_for_a_running_machine() {
    let bench = Bench::new().await;
    let mut record = improvable(&bench, "m-brought", "10.64.0.8").await;
    wish(&bench, &record);
    until(&bench, "m-brought", "it has it", |layers| has(layers, &record)).await;
    record.share = 0;
    wish(&bench, &record);
    until(&bench, "m-brought", "its door is out", |layers| has_code_only(layers, &record)).await;
    bench.memory.0.lock().unwrap().layers.remove(&MemoryLayerName::from(record.layers[1].as_str()));
    record.share = 100;
    wish(&bench, &record);
    until(&bench, "m-brought", "it has it again", |layers| has(layers, &record)).await;
    assert_eq!(bench.phase("m-brought"), Phase::Running);
    bench.end().await;
}

#[tokio::test]
async fn an_improvement_the_cluster_dropped_while_no_machine_had_it_is_saved_anew() {
    let bench = Bench::new().await;
    let mut record = improvable(&bench, "m-anew", "10.64.0.9").await;
    let door = MemoryLayerName::from(record.layers[1].as_str());
    let whole = |bench: &Bench| bench.local.state().memory.get(&door).is_some_and(|found| found.whole);
    wish(&bench, &record);
    until(&bench, "m-anew", "it is in the pool", |_| whole(&bench)).await;
    record.share = 0;
    wish(&bench, &record);
    until(&bench, "m-anew", "its door is out", |layers| has_code_only(layers, &record)).await;
    bench.local.change(|state| state.memory.remove(&door)).unwrap();
    record.share = 100;
    wish(&bench, &record);
    until(&bench, "m-anew", "it has it and the pool too", |layers| has(layers, &record) && whole(&bench)).await;
    bench.end().await;
}

/// Waits until the door is under a machine, or under none: long before a
/// failed merge is tried again.
async fn soon(bench: &Bench, door: &MemoryLayerName, wanted: bool) {
    let open = || {
        let module = bench.memory.0.lock().unwrap();
        module.regions.values().any(|(under, _)| under.contains(door))
    };
    let began = Instant::now();
    while open() != wanted {
        assert!(began.elapsed() < Duration::from_secs(4), "the door is still {}", if wanted { "out" } else { "in" });
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The pool has one layer to a name. So a door that opens again has the next
/// one, and a machine that slept with the old one wakes with the new one only.
#[tokio::test]
async fn a_machine_that_slept_with_an_earlier_door_wakes_with_the_one_of_now() {
    let bench = Bench::new().await;
    let mut record = improvable(&bench, "m-doors", "10.64.0.14").await;
    wish(&bench, &record);
    until(&bench, "m-doors", "it has it", |layers| has(layers, &record)).await;
    go(&bench, "m-doors", Phase::Hibernated).await;
    let old = record.layers[1].clone();
    record.layers[1] = kinship_plan::plan::next_door(&old);
    made(&bench, &record);
    wish(&bench, &record);
    go(&bench, "m-doors", Phase::Running).await;
    until(&bench, "m-doors", "the new door in place of the old", |layers| has(layers, &record) && !layers.contains(&old)).await;
    record.share = 0;
    wish(&bench, &record);
    until(&bench, "m-doors", "no door at all", |layers| has_code_only(layers, &record) && !layers.contains(&old)).await;
    bench.end().await;
}

/// A disk may take many seconds for a record: a withdrawal is noted in memory
/// first.
#[tokio::test]
async fn a_withdrawal_counts_before_its_record_is_written() {
    let bench = Bench::new().await;
    let mut record = improvable(&bench, "m-noted", "10.64.0.13").await;
    let door = MemoryLayerName::from(record.layers[1].as_str());
    let directory = improve::directory(&bench.shared.parts.paths.held);
    // In a server this is a link into memory.
    std::fs::create_dir_all(directory.join(kinship_plan::record::WITHDRAWN)).unwrap();
    wish(&bench, &record);
    soon(&bench, &door, true).await;
    kinship_plan::record::withdraw_now(&directory, &[record.id.clone()]).unwrap();
    soon(&bench, &door, false).await;
    record.share = 0;
    wish(&bench, &record);
    record.share = 100;
    wish(&bench, &record);
    soon(&bench, &door, true).await;
    bench.end().await;
}

/// A full pool refuses every save, and a merge that failed is not tried again
/// for a minute.
#[tokio::test]
async fn a_withdrawal_does_not_wait_for_a_pool_that_refuses() {
    let bench = Bench::new().await;
    let mut record = improvable(&bench, "m-full", "10.64.0.11").await;
    let door = MemoryLayerName::from(record.layers[1].as_str());
    bench.here.lock().unwrap().saving_fails = true;
    for share in [100, 0, 100, 0] {
        record.share = share;
        wish(&bench, &record);
        soon(&bench, &door, share > 0).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    bench.end().await;
}

#[tokio::test]
async fn a_withdrawal_does_not_wait_for_a_slow_pool() {
    let bench = Bench::new().await;
    let mut record = improvable(&bench, "m-slow", "10.64.0.10").await;
    let door = MemoryLayerName::from(record.layers[1].as_str());
    bench.here.lock().unwrap().saving_slowly = true;
    wish(&bench, &record);
    soon(&bench, &door, true).await;
    // Its layers are being saved now, which does not end.
    tokio::time::sleep(Duration::from_millis(300)).await;
    record.share = 0;
    wish(&bench, &record);
    soon(&bench, &door, false).await;
    bench.here.lock().unwrap().saving_slowly = false;
    until(&bench, "m-slow", "the cluster has it so too", |layers| has_code_only(layers, &record)).await;
    bench.end().await;
}

/// The pool may take long, as when a disk is slow. The machine wakes without
/// the improvement then, and is given it as it runs.
#[tokio::test]
async fn a_waking_machine_does_not_wait_for_an_improvement_the_pool_does_not_have_yet() {
    let bench = Bench::new().await;
    let record = improvable(&bench, "m-waking", "10.64.0.15").await;
    go(&bench, "m-waking", Phase::Hibernated).await;
    let door = MemoryLayerName::from(record.layers[1].as_str());
    bench.here.lock().unwrap().saving_slowly = true;
    wish(&bench, &record);
    let began = Instant::now();
    go(&bench, "m-waking", Phase::Running).await;
    assert!(began.elapsed() < Duration::from_secs(4), "it woke after {:?}", began.elapsed());
    soon(&bench, &door, true).await;
    bench.here.lock().unwrap().saving_slowly = false;
    until(&bench, "m-waking", "the cluster has it so too", |layers| has(layers, &record)).await;
    bench.end().await;
}

/// A vmm that does not answer has the machine's other work wait, up to
/// minutes. An improvement needs nothing of it.
#[tokio::test]
async fn a_withdrawal_does_not_wait_for_a_vmm_that_does_not_answer() {
    let bench = Bench::new().await;
    let mut record = improvable(&bench, "m-silent", "10.64.0.16").await;
    let door = MemoryLayerName::from(record.layers[1].as_str());
    let fails = &bench.processes.starts.holding_fails;
    fails.store(1000, std::sync::atomic::Ordering::SeqCst);
    for share in [100, 0, 100, 0] {
        record.share = share;
        wish(&bench, &record);
        soon(&bench, &door, share > 0).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
    assert!(fails.load(std::sync::atomic::Ordering::SeqCst) < 1000, "it was asked, and did not answer");
    fails.store(0, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(bench.phase("m-silent"), Phase::Running);
    bench.end().await;
}

/// A machine that has an improvement and comes to such a server is made
/// without its door. The code stays: a thread may be in it.
#[tokio::test]
async fn a_server_whose_processor_lacks_what_the_code_needs_gives_it_to_no_machine() {
    let bench = Bench::new().await;
    let mut record = improvable(&bench, "m-older", "10.64.0.12").await;
    wish(&bench, &record);
    until(&bench, "m-older", "it has it", |layers| has(layers, &record)).await;
    record.needs = vec!["no_processor_has_this".into()];
    go(&bench, "m-older", Phase::Hibernated).await;
    wish(&bench, &record);
    go(&bench, "m-older", Phase::Running).await;
    until(&bench, "m-older", "its door is out", |layers| has_code_only(layers, &record)).await;
    record.needs.clear();
    wish(&bench, &record);
    until(&bench, "m-older", "it has it again", |layers| has(layers, &record)).await;
    bench.end().await;
}

#[tokio::test]
async fn an_improvement_whose_layers_are_nowhere_holds_up_no_machine() {
    let bench = Bench::new().await;
    let mut record = improvable(&bench, "m-nowhere", "10.64.0.6").await;
    go(&bench, "m-nowhere", Phase::Hibernated).await;
    record.layers = vec!["lost.code".into(), "lost.door".into()];
    wish(&bench, &record);
    go(&bench, "m-nowhere", Phase::Running).await;
    assert!(has_none(&known(&bench, "m-nowhere"), &record));
    bench.end().await;
}

#[tokio::test]
async fn merging_a_machines_layers_leaves_the_improvement_and_its_parent_alone() {
    let bench = Bench::new().await;
    let record = improvable(&bench, "m-long", "10.64.0.7").await;
    wish(&bench, &record);
    until(&bench, "m-long", "the improvement is under it", |layers| has(layers, &record)).await;
    for _ in 0..12 {
        go(&bench, "m-long", Phase::Hibernated).await;
        go(&bench, "m-long", Phase::Running).await;
    }
    until(&bench, "m-long", "its memory is made short with the improvement in it", |layers| {
        layers.len() <= super::super::LONGEST && has(layers, &record)
    })
    .await;
    assert!(bench.memory.0.lock().unwrap().merged > 0, "layers were merged");
    bench.end().await;
}
