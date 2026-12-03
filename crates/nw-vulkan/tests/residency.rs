use nw_memory::{ByteRange, GuestVa, Memory, Protection};
use nw_vulkan::{
    residency::Walk,
    schedule::{Binding, Error, Scheduler, Status, Token},
};
use std::time::{Duration, Instant};
fn range(a: u64, n: usize) -> ByteRange {
    ByteRange::new(GuestVa(a), n as u64).unwrap()
}
fn node(m: &Memory, address: u64, left: u64, right: u64, value: u32, leaf: bool) {
    let bytes: Vec<_> = left
        .to_le_bytes()
        .into_iter()
        .chain(right.to_le_bytes())
        .chain(
            [0u32, 0, 0, u32::MAX, u32::MAX, u32::MAX]
                .into_iter()
                .flat_map(u32::to_le_bytes),
        )
        .chain(value.to_le_bytes())
        .chain(u32::from(leaf).to_le_bytes())
        .collect();
    m.write_exact(GuestVa(address), &bytes).unwrap();
}
fn wait(s: &mut Scheduler, t: Token) -> Result<(), Error> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        s.poll()?;
        if s.status(t)? == Status::CpuVisible {
            return Ok(());
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}
fn output(m: &Memory) -> Binding {
    let id = m.allocate(16).unwrap();
    let mapping = m
        .map(range(0x1000, 16), id, 0, Protection::ReadWrite)
        .unwrap();
    m.write_exact(GuestVa(0x1000), &[0x55; 16]).unwrap();
    m.write_exact(GuestVa(0x1004), &[0; 8]).unwrap();
    Binding {
        mapping,
        range: range(0x1004, 8),
        write: true,
    }
}
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn cold_gpu_pointer_tree_eviction_remap_and_exactly_once_atomic() {
    assert_eq!(nw_vulkan::check_devices().passed(), Some(true));
    let m = Memory::new(4 * 1024 * 1024);
    let out = output(&m);
    let size = 3 * 1024 * 1024;
    let base = 0xffff_0000u64; // nodes cross the 32-bit address boundary
    let alias = 0x9_0000_0000u64;
    let mut backing = m.allocate(size).unwrap();
    let mut mapping = m
        .map(range(base, size), backing, 0, Protection::ReadWrite)
        .unwrap();
    let mut other = m
        .map(range(alias, size), backing, 0, Protection::Read)
        .unwrap();
    let mut s = Scheduler::new(m.clone(), 0, 2, 64 * 1024 * 1024).unwrap();
    for iteration in 0..8u32 {
        // Every retired batch evicts all device representations. The next cold
        // submission must rematerialize complete bytes; aliases share one arena.
        if iteration == 4 {
            m.unmap(other).unwrap();
            m.unmap(mapping).unwrap();
            m.free(backing).unwrap();
            backing = m.allocate(size).unwrap();
            mapping = m
                .map(range(base, size), backing, 0, Protection::ReadWrite)
                .unwrap();
            other = m
                .map(range(alias, size), backing, 0, Protection::Read)
                .unwrap();
        }
        let far = base + 2 * 1024 * 1024;
        node(&m, base, alias + 0x10000, alias + 2 * 1024 * 1024, 1, false);
        node(&m, base + 0x10000, 0, 0, 0x1234_5678, true);
        m.write_exact(GuestVa(base + 0x10000 + 28), &[0; 12])
            .unwrap(); // excludes query point (3,3,3)
        node(
            &m,
            far,
            alias + 0x20000,
            alias + 2 * 1024 * 1024 + 64,
            2,
            false,
        );
        node(&m, base + 0x20000, 0, 0, 0x3141_5926, true);
        m.write_exact(GuestVa(base + 0x20000 + 28), &[0; 12])
            .unwrap();
        node(&m, far + 64, 0, 0, 0xabcd_0000 + iteration, true);
        let t = s
            .submit_first_access(
                &[range(base, size)],
                Walk {
                    root: GuestVa(base),
                    selector: 3,
                    max_steps: 8,
                },
                out,
            )
            .unwrap();
        assert_eq!(m.unmap(mapping), Err(nw_memory::Error::Busy));
        assert_eq!(
            m.protect(other, Protection::None),
            Err(nw_memory::Error::Busy)
        );
        assert!(matches!(m.try_lease(mapping), Err(nw_memory::Error::Busy)));
        wait(&mut s, t).unwrap();
        let mut bytes = [0; 16];
        m.read_exact(GuestVa(0x1000), &mut bytes).unwrap();
        assert_eq!(&bytes[..4], &[0x55; 4]);
        assert_eq!(&bytes[12..], &[0x55; 4]);
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            0xabcd_0000 + iteration
        );
        assert_eq!(
            u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            iteration + 1
        );
        assert_eq!(s.retained_device_objects(), 0);
        assert_eq!(s.stats().live_bytes, 0);
    }
    assert_eq!(s.stats().submitted, 8);
    s.finish().unwrap();
    assert!(s.validation_messages().is_empty());
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn invalid_gpu_addresses_permissions_alignment_and_cycles_never_publish() {
    #[derive(Clone, Copy)]
    enum Tree {
        Leaf,
        Cycle,
        // A leaf whose box excludes the query point.
        Miss,
    }
    for (root, permission, tree, expected) in [
        (
            0x4000,
            Protection::ReadWrite,
            Tree::Leaf,
            Error::InvalidGuestAddress,
        ),
        (0x2000, Protection::None, Tree::Leaf, Error::GuestPermission),
        (
            0x2001,
            Protection::ReadWrite,
            Tree::Leaf,
            Error::GuestAlignment,
        ),
        (
            0x2000,
            Protection::ReadWrite,
            Tree::Cycle,
            Error::TraversalLimit,
        ),
        (0x2000, Protection::ReadWrite, Tree::Miss, Error::NoHit),
        (
            u64::MAX - 3,
            Protection::ReadWrite,
            Tree::Leaf,
            Error::InvalidGuestAddress,
        ),
    ] {
        let m = Memory::new(128);
        let out = output(&m);
        let b = m.allocate(64).unwrap();
        let map = m
            .map(range(0x2000, 64), b, 0, Protection::ReadWrite)
            .unwrap();
        node(&m, 0x2000, 0x2000, 0x2000, 1, !matches!(tree, Tree::Cycle));
        if matches!(tree, Tree::Miss) {
            m.write_exact(GuestVa(0x2000 + 16), &[1; 4]).unwrap();
        }
        m.protect(map, permission).unwrap();
        let mut s = Scheduler::new(m.clone(), 0, 1, 8192).unwrap();
        let walk = Walk {
            root: GuestVa(root),
            selector: 0,
            max_steps: if matches!(tree, Tree::Miss) { 1 } else { 3 },
        };
        let t = s.submit_first_access(&[], walk, out).unwrap();
        assert_eq!(wait(&mut s, t), Err(expected));
        assert_eq!(s.stats().submitted, 1);
        assert_eq!(s.stats().published, 0);
        assert_eq!(s.retained_device_objects(), 0);
        assert_eq!(m.pending_operations().unwrap(), 0);
        if !matches!(expected, Error::TraversalLimit | Error::NoHit) {
            // An unbacked or denied guest access invalidates the run.
            assert_eq!(
                s.submit_first_access(&[], walk, out),
                Err(Error::Memory(nw_memory::Error::Shutdown))
            );
            continue;
        }
        // A walk without a leaf is that query's answer: nothing was published,
        // and memory and the scheduler stay usable for the next walk.
        let mut bytes = [0xff; 8];
        m.read_exact(out.range.start(), &mut bytes).unwrap();
        assert_eq!(bytes, [0; 8]);
        node(&m, 0x2000, 0, 0, 0x600d_1eaf, true);
        let next = s.submit_first_access(&[], walk, out).unwrap();
        wait(&mut s, next).unwrap();
        assert_eq!(s.status(t), Err(expected));
        assert_eq!(
            (
                s.stats().submitted,
                s.stats().gpu_complete,
                s.stats().published
            ),
            (2, 2, 1)
        );
        m.read_exact(out.range.start(), &mut bytes).unwrap();
        assert_eq!(&bytes[..4], &0x600d_1eafu32.to_le_bytes());
        assert_eq!(&bytes[4..], &1u32.to_le_bytes());
        s.finish().unwrap();
        assert!(s.validation_messages().is_empty());
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_node_at_the_top_of_the_address_space_never_wraps_to_address_zero() {
    let m = Memory::new(256);
    let out = output(&m);
    let b = m.allocate(128).unwrap();
    // A leaf at address zero, and a mapping ending four bytes below 2^64.
    m.map(range(0, 64), b, 0, Protection::ReadWrite).unwrap();
    m.map(range(u64::MAX - 67, 64), b, 64, Protection::ReadWrite)
        .unwrap();
    node(&m, 0, 0, 0, 0x0bad, true);
    let mut s = Scheduler::new(m.clone(), 0, 1, 8192).unwrap();
    // The node's second word would end at 2^64, and its later words would
    // wrap around into the leaf at address zero.
    let walk = Walk {
        root: GuestVa(u64::MAX - 7),
        selector: 0,
        max_steps: 1,
    };
    let t = s.submit_first_access(&[], walk, out).unwrap();
    assert_eq!(wait(&mut s, t), Err(Error::InvalidGuestAddress));
    assert_eq!(s.stats().published, 0);
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn the_traversal_stack_holds_exactly_thirty_one_levels() {
    // A left spine of branch nodes: each visit pops one entry and pushes both
    // children, so after `depth` branches `depth + 1` entries are live. The
    // node visited at step 31 finds 31 entries; a branch there must stop,
    // because its two children would need entries 31 and 32 of 32.
    for (branches, expected) in [(31, Ok(())), (32, Err(Error::TraversalDepth))] {
        let m = Memory::new(4096);
        let out = output(&m);
        let base = 0x2000u64;
        let b = m.allocate(33 * 48).unwrap();
        m.map(range(base, 33 * 48), b, 0, Protection::ReadWrite)
            .unwrap();
        for i in 0..33 {
            let at = base + i * 48;
            // Right children are never visited, so address 0 stays unmapped.
            node(&m, at, at + 48, 0, 0x5eed, i >= branches);
        }
        let mut s = Scheduler::new(m.clone(), 0, 1, 64 * 1024).unwrap();
        // Exactly enough steps to reach the node at step 31, so a missing
        // depth check ends with the step cap instead.
        let walk = Walk {
            root: GuestVa(base),
            selector: 0,
            max_steps: 32,
        };
        let t = s.submit_first_access(&[], walk, out).unwrap();
        assert_eq!(wait(&mut s, t), expected, "{branches} branches");
        let mut bytes = [0; 8];
        m.read_exact(out.range.start(), &mut bytes).unwrap();
        let published = if expected.is_ok() { 1u32 } else { 0 };
        assert_eq!(&bytes[4..], &published.to_le_bytes());
        s.finish().unwrap();
        assert!(s.validation_messages().is_empty());
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn adjacent_mappings_and_full_width_guest_addresses() {
    for base in [0, 0xffff_fff0, u64::MAX - 63] {
        let m = Memory::new(128);
        let out = output(&m);
        let b = m.allocate(48).unwrap();
        m.map(range(base, 24), b, 0, Protection::ReadWrite).unwrap();
        m.map(range(base + 24, 24), b, 24, Protection::ReadWrite)
            .unwrap();
        node(&m, base, 0, 0, 0xdead_beef, true);
        let mut s = Scheduler::new(m.clone(), 0, 1, 8192).unwrap();
        let t = s
            .submit_first_access(
                &[range(base, 48)],
                Walk {
                    root: GuestVa(base),
                    selector: 1,
                    max_steps: 1,
                },
                out,
            )
            .unwrap();
        wait(&mut s, t).unwrap();
        let mut bytes = [0; 8];
        m.read_exact(out.range.start(), &mut bytes).unwrap();
        assert_eq!(&bytes[..4], &0xdead_beefu32.to_le_bytes());
        assert_eq!(&bytes[4..], &1u32.to_le_bytes());
        s.finish().unwrap();
        assert!(s.validation_messages().is_empty());
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn first_access_growth_reports_actual_allocations_and_uploads() {
    for size in [64 * 1024, 256 * 1024, 1024 * 1024] {
        let m = Memory::new(size + 16);
        let out = output(&m);
        let b = m.allocate(size).unwrap();
        let base = 0x1_0000_0000;
        let map = m
            .map(range(base, size), b, 0, Protection::ReadWrite)
            .unwrap();
        node(&m, base + size as u64 - 48, 0, 0, 0x5678_1234, true);
        let mut s = Scheduler::new(m.clone(), 0, 1, 64 * 1024 * 1024).unwrap();
        let t = s
            .submit_first_access(
                &[map.range()],
                Walk {
                    root: GuestVa(base + size as u64 - 48),
                    selector: 0,
                    max_steps: 1,
                },
                out,
            )
            .unwrap();
        let usage = s.allocation_usage();
        // Data, output and two six-word table rows.
        assert_eq!(usage.uploaded_bytes, size as u64 + 16 + 2 * 24);
        // #111 decided against importing host memory: every read-only
        // group takes the upload path. A tripwire: it fails once someone
        // wires an import into the scheduler without revisiting that.
        assert_eq!(usage.imported_bytes, 0);
        // The read-only data group has an upload and a device buffer, the
        // output group also a readback, and the walk adds the arena, the
        // table, and the result buffer and its readback.
        assert_eq!(usage.allocations, 9);
        assert!(usage.allocated_bytes >= 3 * size as u64 + 4 * 16 + 2 * 24 + 2 * 20);
        assert_eq!(usage.resident_bytes, None);
        println!(
            "mapped_bytes={} uploaded_bytes={} allocated_bytes={} device_local_bytes={} allocations={} resident_bytes=unavailable",
            size + 16,
            usage.uploaded_bytes,
            usage.allocated_bytes,
            usage.device_local_bytes,
            usage.allocations
        );
        wait(&mut s, t).unwrap();
        let mut bytes = [0; 8];
        m.read_exact(out.range.start(), &mut bytes).unwrap();
        assert_eq!(&bytes[..4], &0x5678_1234u32.to_le_bytes());
        assert_eq!(&bytes[4..], &1u32.to_le_bytes());
        assert_eq!(s.allocation_usage().allocated_bytes, 0);
        assert_eq!(s.allocation_usage().allocations, 0);
        s.finish().unwrap();
    }
}
