//! Pooling global allocator for small allocations (<=512 bytes, align <=16).
//! Table nodes and small table array buffers dominate allocation traffic in
//! allocation-heavy Lua workloads; a lock-free size-class freelist avoids a
//! libc malloc/free per object while keeping the exact Layout contract.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;

const CLASSES: usize = 32; // 16..=512 bytes in 16-byte steps
const CHUNK_TARGET: usize = 65536; // bytes per pooled arena chunk

struct FreeListsInner {
    free: [*mut u8; CLASSES],
    bump: [*mut u8; CLASSES],
    left: [usize; CLASSES],
}
struct FreeLists(UnsafeCell<FreeListsInner>);
// lua514rs is a single-threaded interpreter.
unsafe impl Sync for FreeLists {}
static FREE: FreeLists = FreeLists(UnsafeCell::new(FreeListsInner {
    free: [std::ptr::null_mut(); CLASSES],
    bump: [std::ptr::null_mut(); CLASSES],
    left: [0; CLASSES],
}));

#[inline(always)]
fn class_of(layout: Layout) -> usize {
    let sz = layout.size();
    if sz == 0 || sz > 512 || layout.align() > 16 {
        return usize::MAX;
    }
    (sz + 15) >> 4
}

pub struct PoolAlloc;

impl PoolAlloc {
    #[inline(always)]
    unsafe fn pop(cls: usize) -> *mut u8 {
        let lists = &mut *FREE.0.get();
        let idx = cls - 1;
        let cur = lists.free[idx];
        if !cur.is_null() {
            lists.free[idx] = *(cur as *const *mut u8);
            return cur;
        }
        let left = lists.left[idx];
        if left > 0 {
            let b = lists.bump[idx];
            let sz = cls * 16;
            let nl = left - 1;
            lists.left[idx] = nl;
            if nl > 0 {
                lists.bump[idx] = b.sub(sz);
            } else {
                lists.bump[idx] = std::ptr::null_mut();
            }
            return b;
        }
        Self::refill(cls)
    }
    #[inline(always)]
    unsafe fn push(cls: usize, p: *mut u8) {
        let lists = &mut *FREE.0.get();
        let idx = cls - 1;
        *(p as *mut *mut u8) = lists.free[idx];
        lists.free[idx] = p;
    }
    #[cold]
    unsafe fn refill(cls: usize) -> *mut u8 {
        let sz = cls * 16;
        let blocks = (CHUNK_TARGET / sz).max(16);
        // Over-allocate by one cache line and align the base ourselves: keeps
        // 64/128-byte blocks cache-line aligned without the slower aligned
        // allocation path.
        let total = sz * blocks + 64;
        let layout = Layout::from_size_align_unchecked(total, 16);
        let raw = System.alloc(layout);
        if raw.is_null() {
            return std::ptr::null_mut();
        }
        let base = ((raw as usize + 63) & !63) as *mut u8;
        let lists = &mut *FREE.0.get();
        let idx = cls - 1;
        // Allocate descending within a chunk so postorder tree allocation
        // yields reverse-preorder (nearly ascending) GC mark traversal.
        if blocks > 1 {
            lists.bump[idx] = base.add(sz * (blocks - 2));
            lists.left[idx] = blocks - 1;
        } else {
            lists.bump[idx] = std::ptr::null_mut();
            lists.left[idx] = 0;
        }
        base.add(sz * (blocks - 1))
    }
}

unsafe impl GlobalAlloc for PoolAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let cls = class_of(layout);
        if cls == usize::MAX {
            return System.alloc(layout);
        }
        let p = Self::pop(cls);
        if !p.is_null() {
            return p;
        }
        Self::refill(cls)
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let cls = class_of(layout);
        if cls == usize::MAX {
            System.dealloc(ptr, layout);
            return;
        }
        Self::push(cls, ptr);
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let cls = class_of(layout);
        if cls == usize::MAX {
            return System.alloc_zeroed(layout);
        }
        let p = Self::pop(cls);
        let p = if p.is_null() { Self::refill(cls) } else { p };
        if !p.is_null() {
            std::ptr::write_bytes(p, 0, layout.size());
        }
        p
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let old_cls = class_of(layout);
        if let Ok(new_layout) = Layout::from_size_align(new_size, layout.align()) {
            let new_cls = class_of(new_layout);
            if old_cls != usize::MAX && new_cls == old_cls {
                return ptr;
            }
            let np = self.alloc(new_layout);
            if !np.is_null() {
                std::ptr::copy_nonoverlapping(ptr, np, layout.size().min(new_size));
                self.dealloc(ptr, layout);
            }
            np
        } else {
            System.realloc(ptr, layout, new_size)
        }
    }
}
