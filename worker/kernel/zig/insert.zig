const std = @import("std");
const abi = @import("abi.zig");
const kernel = @import("kernel.zig");
const freeze = @import("freeze.zig");
const Chain = @import("Chain.zig");
const Layer = @import("Layer.zig");
const Region = @import("Region.zig");

/// The most pages a layer put into a chain, or taken out of one, may have: the module's lock is held while its
/// pages are unmapped, and no other machine's work waits long for that.
pub const most_pages = 64;

pub const Error = error{ TooDeep, TooLarge, OutOfMemory };

/// Where the layer named lies in `chain`, below its own layer; null when it does not.
pub fn find(chain: *const Chain, name: *const abi.Name) ?u32 {
    for (chain.layers[0 .. chain.depth - 1], 0..) |layer, at| {
        if (std.mem.eql(u8, &layer.name, name)) return @intCast(at);
    }
    return null;
}

/// Puts `layer` into `into`'s chain directly above the layer at `at`. The machine runs on: each page the layer has is
/// the old one or the new one to every reader, never a mix. Answers how many of its pages a layer above it has too, so
/// that this machine does not see them. Under the module's lock.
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

/// Takes the layer at `at` out of `from`'s chain, as `above` put it in. Under the module's lock.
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

/// Makes `chain` the region's, waits until no fault uses the one before, then unmaps the pages of `changed` that no
/// layer of `chain` from `higher` up has, so that the next access of each finds what the new chain gives.
fn put(region: *Region, chain: *Chain, changed: *Layer, higher: u32) u32 {
    const old = region.chain;
    @atomicStore(*Chain, &region.chain, chain, .release);
    freeze.waitForFaults(region);
    var hidden: u32 = 0;
    var index: u64 = 0;
    while (kernel.store.next(changed.store, &index)) : (index += 1) {
        const bucket = Region.bucketOf(index);
        // Held over the look and the marks: a write that copied the page up in between would lose its mark.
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
