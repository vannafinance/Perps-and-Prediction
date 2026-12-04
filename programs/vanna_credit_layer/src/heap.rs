//! The core's global allocator: a bump allocator that grows UP from the start of the heap region.
//!
//! The SDK's default allocator hands out memory from the END of a fixed 32 KiB region, so a program
//! can't use a larger heap even when its transaction asks for one. A `margin_execute` into a long
//! Jupiter route (e.g. one xStock into another, ~28 route accounts) next to a full set of position
//! groups and agent segments needs more than 32 KiB and failed with "memory allocation failed".
//!
//! Growing upward keeps every instruction that fits in the default 32 KiB working exactly as before
//! (it never touches memory past what it uses), while a transaction that requests a bigger heap
//! frame (`ComputeBudgetInstruction::request_heap_frame`, up to 256 KiB) can use all of it.
//! Allocating past the frame the transaction actually got faults the instruction, the same outcome
//! as the old "memory allocation failed". Memory is never freed (as with the default allocator).
#![cfg(all(target_os = "solana", feature = "custom-heap", not(feature = "no-entrypoint")))]

use std::alloc::{GlobalAlloc, Layout};

/// Start of the program heap region (`solana_program::entrypoint::HEAP_START_ADDRESS`).
const HEAP_START: usize = 0x300000000;
/// Largest heap frame a transaction can request (`MAX_HEAP_FRAME_BYTES`).
const HEAP_MAX: usize = 256 * 1024;

struct UpwardBump;

unsafe impl GlobalAlloc for UpwardBump {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // The first word of the heap holds the next free address; the heap starts zeroed.
        let next = HEAP_START as *mut usize;
        let mut pos = *next;
        if pos == 0 {
            pos = HEAP_START + core::mem::size_of::<usize>();
        }
        let aligned = match pos.checked_add(layout.align() - 1) {
            Some(p) => p & !(layout.align() - 1),
            None => return core::ptr::null_mut(),
        };
        match aligned.checked_add(layout.size()) {
            Some(end) if end <= HEAP_START + HEAP_MAX => {
                *next = end;
                aligned as *mut u8
            }
            _ => core::ptr::null_mut(),
        }
    }

    #[inline]
    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {}
}

#[global_allocator]
static ALLOCATOR: UpwardBump = UpwardBump;
