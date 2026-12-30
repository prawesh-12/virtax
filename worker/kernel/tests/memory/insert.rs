use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use virtax_host_module::{
    Control, InsertFailure, MemoryLayerName, PAGE, Pages, Region, TakeOutFailure, Under,
};
use virtax_machine::Bytes;

use crate::common::{
    Base, PAGES, forgotten, freeze, frozen_layer, layer, mapped, own, pages, removed,
};
use crate::mapping::{Address, Mapping};

/// The offset within a page of the byte that the tests change, the same as in
/// [`Mapping::write`].
const AT: usize = 100;
const NEW: u8 = 0xee;

fn byte_of(memory: &Address, index: u64, at: usize) -> u8 {
    let offset = usize::try_from(index * PAGE).unwrap() + at;
    // SAFETY: the byte lies inside the live mapping the address is of.
    unsafe { memory.0.add(offset).read_volatile() }
}

fn under(region: &Region) -> Vec<MemoryLayerName> {
    region
        .chain
        .under
        .iter()
        .map(|under| match under {
            Under::Shared(layer) | Under::Provided(layer) => layer.clone(),
        })
        .collect()
}

/// Creates a shared layer over `over` that contains only the pages in
/// `changed`, with the byte at [`AT`] set to `byte`. The region used to write
/// it is removed.
fn improvement(
    control: &Control,
    name: &str,
    size: u64,
    over: &[MemoryLayerName],
    changed: &[u64],
    byte: u8,
) -> MemoryLayerName {
    let (region, mapping) = mapped(control, size, over, name);
    for &index in changed {
        mapping.write(index, byte);
    }
    let region = freeze(control, &region);
    let made = frozen_layer(&region);
    removed(control, vec![(region, mapping)]);
    made
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_layer_put_in_changes_its_pages_for_running_machines_and_taken_out_gives_the_old_ones_back() {
    let run = std::process::id();
    let control = crate::common::open().unwrap();
    let base = Base::imported(&control, &format!("insert-{run}"), PAGES);
    let over = [base.layer.clone()];
    let better = improvement(
        &control,
        &format!("insert-made-{run}"),
        PAGES,
        &over,
        &[7],
        NEW,
    );
    let machines: Vec<(Region, Mapping)> = (0..20)
        .map(|fork| mapped(&control, PAGES, &over, &format!("insert-{run}-{fork}")))
        .collect();
    let old: Vec<Vec<u8>> = (0..PAGES).map(crate::common::base_page).collect();
    for (fork, (_, mapping)) in machines.iter().enumerate() {
        mapping.write(20 + fork as u64, 1);
        for index in 0..PAGES {
            let _ = mapping.page(index)[AT];
        }
    }
    let expect = |mapping: &Mapping, fork: usize, changed: bool| {
        for index in 0..PAGES {
            let mut wanted = old[index as usize].clone();
            if index == 7 && changed {
                wanted[AT] = NEW;
            }
            if index == 20 + fork as u64 {
                wanted[AT] = 1;
            }
            assert_eq!(
                mapping.page(index),
                &wanted[..],
                "fork {fork}, page {index}"
            );
        }
    };
    let started = Instant::now();
    for (region, _) in &machines {
        let made = control
            .insert(&region.name, &better, &base.layer)
            .unwrap()
            .unwrap();
        assert_eq!(made.hidden, 0);
        assert_eq!(
            under(&made.region),
            vec![base.layer.clone(), better.clone()]
        );
        assert_eq!(made.region.chain.own, region.chain.own);
    }
    let took = started.elapsed();
    for (fork, (_, mapping)) in machines.iter().enumerate() {
        expect(mapping, fork, true);
    }
    for (region, _) in &machines {
        let made = control.take_out(&region.name, &better).unwrap().unwrap();
        assert_eq!(made.hidden, 0);
        assert_eq!(under(&made.region), vec![base.layer.clone()]);
    }
    for (fork, (_, mapping)) in machines.iter().enumerate() {
        expect(mapping, fork, false);
    }
    println!(
        "virtax-try: a layer of one page put into 20 mapped regions in {} us",
        took.as_micros()
    );
    removed(&control, machines);
    forgotten(&control, [&better]);
    base.forgotten(&control);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_machine_with_its_own_copy_of_the_page_keeps_it_and_is_told() {
    let run = std::process::id();
    let control = crate::common::open().unwrap();
    let base = Base::imported(&control, &format!("insert-own-{run}"), PAGES);
    let over = [base.layer.clone()];
    let better = improvement(
        &control,
        &format!("insert-own-made-{run}"),
        PAGES,
        &over,
        &[7, 8],
        NEW,
    );
    let (region, mapping) = mapped(&control, PAGES, &over, &format!("insert-own-{run}"));
    mapping.write(7, 3);
    let made = control
        .insert(&region.name, &better, &base.layer)
        .unwrap()
        .unwrap();
    assert_eq!(made.hidden, 1, "page 7 is the machine's own, page 8 is not");
    assert_eq!(mapping.page(7)[AT], 3);
    assert_eq!(mapping.page(8)[AT], NEW);
    mapping.write(7, 4);
    assert_eq!(mapping.page(7)[AT], 4);
    assert_eq!(
        control
            .take_out(&region.name, &better)
            .unwrap()
            .unwrap()
            .hidden,
        1
    );
    assert_eq!(mapping.page(7)[AT], 4);
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&better]);
    base.forgotten(&control);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_moving_machine_is_told_the_pages_a_layer_changed() {
    let run = std::process::id();
    let control = crate::common::open().unwrap();
    let base = Base::imported(&control, &format!("insert-told-{run}"), PAGES);
    let over = [base.layer.clone()];
    let better = improvement(
        &control,
        &format!("insert-told-made-{run}"),
        PAGES,
        &over,
        &[7, 8],
        NEW,
    );
    let (region, mapping) = mapped(&control, PAGES, &over, &format!("insert-told-{run}"));
    let written = || {
        let told = control
            .written(&region.name, Bytes(PAGES * PAGE))
            .unwrap()
            .unwrap();
        pages(&told)
    };
    mapping.write(8, 3);
    assert_eq!(written(), vec![(8, 1)]);
    control
        .insert(&region.name, &better, &base.layer)
        .unwrap()
        .unwrap();
    assert_eq!(
        written(),
        vec![(7, 1)],
        "page 8 is the machine's own: nothing changed there"
    );
    control.take_out(&region.name, &better).unwrap().unwrap();
    assert_eq!(written(), vec![(7, 1)]);
    assert_eq!(written(), vec![]);
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&better]);
    base.forgotten(&control);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_layer_that_cannot_be_put_in_changes_nothing() {
    let run = std::process::id();
    let control = crate::common::open().unwrap();
    let base = Base::imported(&control, &format!("insert-wrong-{run}"), PAGES);
    let over = [base.layer.clone()];
    let better = improvement(
        &control,
        &format!("insert-wrong-made-{run}"),
        PAGES,
        &over,
        &[7],
        NEW,
    );
    let large: Vec<u64> = (0..65).collect();
    let (wide, wide_mapping) = mapped(&control, 128, &[], &format!("insert-wide-{run}"));
    let wide = {
        wide_mapping.write(100, 1);
        freeze(&control, &wide)
    };
    let floor = frozen_layer(&wide);
    let too_large = improvement(
        &control,
        &format!("insert-large-{run}"),
        128,
        &[floor.clone()],
        &large,
        NEW,
    );
    let (region, mapping) = mapped(&control, PAGES, &over, &format!("insert-wrong-{run}"));
    let nowhere = MemoryLayerName::try_from(format!("nowhere-{run}").as_str()).unwrap();
    assert!(matches!(
        control.insert(&region.name, &nowhere, &base.layer).unwrap(),
        Err(InsertFailure::NoSuchLayer(_))
    ));
    assert!(matches!(
        control
            .insert(&region.name, &better, &region.chain.own)
            .unwrap(),
        Err(InsertFailure::NotTogether(_))
    ));
    assert!(matches!(
        control.take_out(&region.name, &better).unwrap(),
        Err(TakeOutFailure::NotTogether(_))
    ));
    assert!(
        control
            .insert(&region.name, &region.chain.own, &base.layer)
            .is_err()
    );
    assert!(
        control.insert(&region.name, &floor, &base.layer).is_err(),
        "another size"
    );
    assert!(
        control.take_out(&region.name, &base.layer).is_err(),
        "a layer from a file stays"
    );
    assert!(
        control.insert(&wide.name, &too_large, &floor).is_err(),
        "65 pages"
    );
    assert_eq!(mapping.page(7), &crate::common::base_page(7)[..]);
    control
        .insert(&region.name, &better, &base.layer)
        .unwrap()
        .unwrap();
    assert!(matches!(
        control.insert(&region.name, &better, &base.layer).unwrap(),
        Err(InsertFailure::LayerExists(_))
    ));
    assert!(matches!(
        control.forget(&better).unwrap(),
        Err(virtax_host_module::ForgetFailure::LayerInUse(_))
    ));
    removed(&control, vec![(region, mapping), (wide, wide_mapping)]);
    forgotten(&control, [&better, &too_large, &floor]);
    base.forgotten(&control);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_full_chain_takes_no_more_and_a_changed_one_freezes_and_merges_as_any() {
    let run = std::process::id();
    let control = crate::common::open().unwrap();
    let (mut region, mapping) = mapped(&control, PAGES, &[], &format!("insert-full-{run}"));
    for index in 0..PAGES {
        mapping.write(index, 1);
    }
    region = freeze(&control, &region);
    let floor = frozen_layer(&region);
    let better = improvement(
        &control,
        &format!("insert-full-made-{run}"),
        PAGES,
        &[floor.clone()],
        &[7],
        NEW,
    );
    let made = control
        .insert(&region.name, &better, &floor)
        .unwrap()
        .unwrap();
    region = made.region;
    mapping.write(9, 5);
    region = freeze(&control, &region);
    mapping.write(10, 6);
    region = freeze(&control, &region);
    let layers = under(&region);
    let merged = layer(&format!("insert-full-merged-{run}"));
    region = control
        .merge(&region.name, &layers[1..], &merged)
        .unwrap()
        .unwrap();
    assert_eq!(under(&region), vec![floor.clone(), merged.clone()]);
    let seen = |mapping: &Mapping| [7, 9, 10, 11].map(|index| mapping.page(index)[AT]);
    assert_eq!(seen(&mapping), [NEW, 5, 6, 1]);
    forgotten(&control, &layers[1..]);
    let better = improvement(
        &control,
        &format!("insert-full-again-{run}"),
        PAGES,
        &[floor.clone()],
        &[11],
        NEW,
    );
    while under(&region).len() < 63 {
        region = freeze(&control, &region);
    }
    let full = control.insert(&region.name, &better, &floor).unwrap_err();
    assert_eq!(full.raw_os_error(), Some(libc::ENOSPC));
    assert_eq!(seen(&mapping), [NEW, 5, 6, 1]);
    let layers = under(&region);
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, &layers);
    forgotten(&control, [&better]);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn threads_that_read_and_write_meanwhile_see_the_old_byte_or_the_new_and_lose_no_write() {
    let run = std::process::id();
    let control = crate::common::open().unwrap();
    let base = Base::imported(&control, &format!("insert-race-{run}"), PAGES);
    let over = [base.layer.clone()];
    let better = improvement(
        &control,
        &format!("insert-race-made-{run}"),
        PAGES,
        &over,
        &[7, 8],
        NEW,
    );
    let (region, mapping) = mapped(&control, PAGES, &over, &format!("insert-race-{run}"));
    let (stop, reads, writes) = (AtomicBool::new(false), AtomicU64::new(0), AtomicU64::new(0));
    let old = [7u64, 8].map(|index| crate::common::base_page(index)[AT]);
    let mut rounds = 0u64;
    let address = mapping.address();
    std::thread::scope(|scope| {
        let (stop, reads, writes, mapping) = (&stop, &reads, &writes, &address);
        for _ in 0..2 {
            scope.spawn(move || {
                let mut count = 0;
                while !stop.load(Ordering::Relaxed) {
                    for (at, index) in [7u64, 8].into_iter().enumerate() {
                        let byte = byte_of(mapping, index, AT);
                        assert!(
                            byte == old[at] || byte == NEW,
                            "page {index} reads {byte:#x}"
                        );
                        assert_eq!(u64::from(byte_of(mapping, index, 0)), index);
                        count += 1;
                    }
                }
                reads.fetch_add(count, Ordering::Relaxed);
            });
        }
        scope.spawn(move || {
            let mut byte = 0u8;
            while !stop.load(Ordering::Relaxed) {
                byte = byte.wrapping_add(1);
                for index in 32..48 {
                    mapping.write(index, byte);
                }
                for index in 32..48 {
                    assert_eq!(
                        byte_of(mapping, index, AT),
                        byte,
                        "a write to page {index} is lost"
                    );
                }
                writes.fetch_add(16, Ordering::Relaxed);
            }
        });
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            control
                .insert(&region.name, &better, &base.layer)
                .unwrap()
                .unwrap();
            assert_eq!(byte_of(mapping, 7, AT), NEW, "seen as soon as it is in");
            control.take_out(&region.name, &better).unwrap().unwrap();
            assert_eq!(byte_of(mapping, 7, AT), old[0], "gone as soon as it is out");
            rounds += 1;
        }
        stop.store(true, Ordering::Relaxed);
    });
    println!(
        "virtax-try: a layer put in and taken out {rounds} times under {} reads and {} writes",
        reads.load(Ordering::Relaxed),
        writes.load(Ordering::Relaxed)
    );
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&better]);
    base.forgotten(&control);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_region_made_over_a_layer_put_in_reads_as_the_machines_that_have_it() {
    let run = std::process::id();
    let control = crate::common::open().unwrap();
    let base = Base::imported(&control, &format!("insert-wake-{run}"), PAGES);
    let over = [base.layer.clone()];
    let better = improvement(
        &control,
        &format!("insert-wake-made-{run}"),
        PAGES,
        &over,
        &[7],
        NEW,
    );
    let region = control
        .create(
            Bytes(PAGES * PAGE),
            &[base.layer.clone(), better.clone()],
            &own(),
        )
        .unwrap()
        .unwrap();
    let mut page = vec![0u8; PAGE as usize];
    let wanted = Pages {
        from: Bytes(7 * PAGE),
        size: Bytes(PAGE),
    };
    control
        .read(&region.name, wanted, &mut page)
        .unwrap()
        .unwrap();
    assert_eq!(page[AT], NEW);
    control.remove(&region.name).unwrap().unwrap();
    forgotten(&control, [&better]);
    base.forgotten(&control);
}
