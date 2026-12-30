const std = @import("std");
const abi = @import("abi.zig");
const kernel = @import("kernel.zig");
const freeze = @import("freeze.zig");
const Chain = @import("Chain.zig");
const Layer = @import("Layer.zig");
const Region = @import("Region.zig");

/// The maximum number of pages in a layer that is inserted or removed. The module's lock is held while the pages are
/// unmapped, so this limits how long other machines wait.
pub const most_pages = 64;

pub const Error = error{ TooDeep, TooLarge, OutOfMemory };

/// The position of the named layer in `chain`, not counting the region's own layer. Null if it is not there.
pub fn find(chain: *const Chain, name: *const abi.Name) ?u32 {
    for (chain.layers[0 .. chain.depth - 1], 0..) |layer, at| {
        if (std.mem.eql(u8, &layer.name, name)) return @intCast(at);
    }
    return null;
}

/// Inserts `layer` into the chain of `into`, directly above the layer at `at`, while the machine keeps running. Every
/// reader sees each page either in the old or in the new version, never a mix. Returns how many of the layer's pages
/// are hidden from this machine, because a higher layer has them too. The caller must hold the module's lock.
pub fn above(into: *Region, at: u32, layer: *Layer) Error!u32 {
    const old = into.chain;
    if (old.depth >= abi.most_layers) return error.TooDeep;
    if (isLarge(layer)) return error.TooLarge;
    const chain = kernel.heap.make(Chain) orelse return error.OutOfMemory;
    chain.depth = old.depth + 1;
    @memcpy(chain.layers[0 .. at + 1], old.layers[0 .. at + 1]);
    chain.layers[at + 1] = layer;
    @memcpy(chain.layers[at + 2 .. chain.depth], old.layers[at + 1 .. old.depth]);
    layer.under += 1;
    layer.hold();
    return put(into, chain, layer, at + 2);
}

/// Removes the layer at `at` from the chain of `from`. The caller must hold the module's lock.
pub fn out(from: *Region, at: u32) Error!u32 {
    const old = from.chain;
    const layer = old.layers[at];
    if (isLarge(layer)) return error.TooLarge;
    const chain = kernel.heap.make(Chain) orelse return error.OutOfMemory;
    chain.depth = old.depth - 1;
    @memcpy(chain.layers[0..at], old.layers[0..at]);
    @memcpy(chain.layers[at..chain.depth], old.layers[at + 1 .. old.depth]);
    const hidden = put(from, chain, layer, at);
    layer.under -= 1;
    layer.putLater();
    return hidden;
}

/// Installs `chain` as the region's chain and waits until no page fault still uses the old one. Then unmaps the pages
/// of `changed` that no layer from `higher` up has, so that the next access finds the page of the new chain.
fn put(region: *Region, chain: *Chain, changed: *Layer, higher: u32) u32 {
    const old = region.chain;
    @atomicStore(*Chain, &region.chain, chain, .release);
    freeze.waitForFaults(region);
    var hidden: u32 = 0;
    var index: u64 = 0;
    while (kernel.store.next(changed.store, &index)) : (index += 1) {
        const bucket = Region.bucketOf(index);
        // Hold the lock for both the check and the mark. Otherwise a write that copies the page in between would lose
        // its mark.
        kernel.lock.holdBucket(region.table, bucket);
        defer kernel.lock.releaseBucket(region.table, bucket);
        if (has(chain.layers[higher..chain.depth], index)) {
            hidden += 1;
            continue;
        }
        region.markReleased(index);
        region.zap(index, 1);
    }
    freeze.retire(old);
    return hidden;
}

fn has(layers: []const *Layer, index: u64) bool {
    for (layers) |layer| {
        if (kernel.store.get(layer.store, index) != null or kernel.store.slot(layer.store, index) != 0) return true;
    }
    return false;
}

fn isLarge(layer: *Layer) bool {
    var count: u32 = 0;
    var index: u64 = 0;
    while (kernel.store.next(layer.store, &index)) : (index += 1) {
        count += 1;
        if (count > most_pages) return true;
    }
    return false;
}
