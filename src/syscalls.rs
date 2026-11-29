use crate::{Emulator, MMAP_END, MMAP_START, Prot, Region, Result, page_down, page_up};
mod files;
mod output;
mod procfs;
mod system;

fn file_error(error: Box<dyn std::error::Error>) -> Result<u64> {
    match error.downcast::<crate::vfs::Error>() {
        Ok(error) => Ok(error.result()),
        Err(error) => Err(error),
    }
}

/// `PROT_READ | PROT_WRITE | PROT_EXEC`.
///
/// Linux derives mapping permissions from these three bits only and ignores
/// the rest of a guest-supplied `prot` (including `PROT_GROWSDOWN`/`GROWSUP`,
/// which `mprotect` explicitly clears). Unicorn instead rejects a permission
/// word with any unknown bit, so the value has to be masked before use.
const PROT_MASK: u32 = 0b111;

impl Emulator {
    pub(crate) fn syscall(&mut self, guest_nr: u64, mut a: [u64; 6], pc: u64) -> Result<u64> {
        let nr = self
            .architecture()
            .syscall(guest_nr, &mut a)
            .unwrap_or(u64::MAX);
        let event = if self.trace.syscalls {
            Some(self.syscall_event(guest_nr, nr, a, pc, self.lr()?))
        } else {
            None
        };
        let result = self.dispatch_syscall(guest_nr, nr, a, pc);
        if let Some(event) = event {
            let returned = result
                .as_ref()
                .ok()
                .copied()
                .filter(|_| matches!(self.threads.action, crate::threads::Action::Continue));
            self.emit_syscall(event, returned);
        }
        result
    }
    fn dispatch_syscall(&mut self, guest_nr: u64, nr: u64, a: [u64; 6], pc: u64) -> Result<u64> {
        let errno = |n: i64| (-n) as u64;
        Ok(match nr {
            23 | 24 | 25 | 34 | 35 | 38 | 46 | 48 | 56 | 57 | 61 | 62 | 63 | 64 | 67 | 68 | 78
            | 79 | 80 | 82 | 83 | 276 => self.file_syscall(nr, a)?,
            140 if self.architecture() == crate::arch::Architecture::Arm32 => {
                self.file_syscall(nr, a)?
            }
            66 => self.writev_output(a[0], a[1], a[2]),
            160 => self.uname(a[0]),
            167 => match a[0] {
                0x53564d41 => 0,
                15 => {
                    let mut bytes = Vec::new();
                    for i in 0..16 {
                        let byte = self.read_bytes(a[1] + i, 1).ok().map_or(0, |v| v[0]);
                        if byte == 0 {
                            break;
                        }
                        bytes.push(byte);
                    }
                    self.process_name = String::from_utf8_lossy(&bytes).into_owned();
                    0
                }
                16 => {
                    let bytes = self.process_name.as_bytes().to_vec();
                    let length = bytes.len().min(15);
                    if self.write_bytes(a[1], &bytes[..length]).is_err()
                        || self.write_bytes(a[1] + length as u64, &[0]).is_err()
                    {
                        errno(14)
                    } else {
                        0
                    }
                }
                _ => errno(22),
            },
            93 | 94 => self.exit_thread(a[0], nr == 94, pc)?,
            96 => self.threads.set_tid_address(a[0]),
            98 => self.futex(a, pc)?,
            101 | 115 | 124 => {
                if self.threads.depth == 1 && self.threads.has_runnable() {
                    self.threads.action = crate::threads::Action::Yield;
                }
                0
            }
            99 | 132 | 135 | 233 => 0,
            172 => crate::threads::MAIN_TID as u64,
            173 => 1,
            178 => self.threads.tid() as u64,
            220 => self.clone_thread(a)?,
            113 | 169 => {
                let clock = if nr == 169 || a[0] == 0 {
                    crate::source::Clock::Realtime
                } else {
                    crate::source::Clock::Monotonic
                };
                let time = self.source.time(clock)?;
                let out = if nr == 169 { a[0] } else { a[1] };
                if out != 0 {
                    self.write_pointer(out, time.sec as u64)?;
                    self.write_pointer(
                        out + self.pointer_size(),
                        (if nr == 169 {
                            time.nsec / 1000
                        } else {
                            time.nsec
                        }) as u64,
                    )?;
                }
                if nr == 169 && a[1] != 0 {
                    self.write_u64(a[1], 0)?;
                }
                0
            }
            278 => {
                let mut buffer = vec![0; a[1].min(crate::vfs::IO_LIMIT) as usize];
                let mut count = 0;
                loop {
                    count += self.source.random(&mut buffer[count..])?;
                    if count == buffer.len() {
                        break;
                    }
                }
                self.write_bytes(a[0], &buffer)?;
                count as u64
            }
            174..=177 => 10000,
            214 => {
                if a[0] < crate::BRK_START {
                    self.brk
                } else {
                    let old_end = page_up(self.brk);
                    let new_end = page_up(a[0]);
                    if new_end > old_end {
                        if self
                            .cpu_mut()?
                            .mem_map(old_end, new_end - old_end, Prot::READ | Prot::WRITE)
                            .is_err()
                        {
                            return Ok(errno(12));
                        } else {
                            self.brk = a[0];
                            self.brk
                        }
                    } else if new_end < old_end {
                        if self.unmap(new_end, old_end - new_end).is_err() {
                            self.brk
                        } else {
                            self.brk = a[0];
                            self.brk
                        }
                    } else {
                        self.brk = a[0];
                        self.brk
                    }
                }
            }
            215 => {
                // Linux `do_munmap` rejects an unaligned address or a range
                // wrapping the address space with EINVAL, then rounds the
                // length up and treats an empty range as success. Validate
                // before touching any bookkeeping so a bad request cannot
                // release tracked regions.
                let length = page_up(a[1]);
                if page_down(a[0]) != a[0] || a[0].checked_add(length).is_none() {
                    return Ok(errno(22));
                }
                if length == 0 {
                    return Ok(0);
                }
                if self.unmap_tracked(a[0], length).is_err() {
                    errno(22)
                } else {
                    0
                }
            }
            222 => {
                let length = page_up(a[1]);
                if length == 0 {
                    return Ok(errno(22));
                }
                // Linux builds the mapping from `PROT_READ|WRITE|EXEC` only
                // (`calc_vm_prot_bits`) and ignores every other bit, while
                // Unicorn rejects a permission word with unknown bits. Masking
                // keeps `PROT_GROWSDOWN`/`GROWSUP` and stray bits from turning
                // a valid request into `ENOMEM`.
                let permissions = Prot(a[2] as u32 & PROT_MASK);
                let fixed = a[3] & 16 != 0;
                if fixed && (page_down(a[0]) != a[0] || a[0].checked_add(length).is_none()) {
                    return Ok(errno(22));
                }
                let address = if fixed {
                    // `MAP_FIXED` replaces the requested range, but heap, `brk`,
                    // stack and trampoline pages are not replaceable. Reject the
                    // whole request before releasing anything: otherwise the
                    // tracked part is unmapped, `mem_map` fails on the remaining
                    // pages and the guest loses memory that is still recorded.
                    if self.has_untracked_mapping(a[0], a[0] + length)? {
                        return Ok(errno(12));
                    }
                    if self.unmap_tracked(a[0], length).is_err() {
                        return Ok(errno(22));
                    }
                    a[0]
                } else {
                    match self.lowest_mmap_gap(length) {
                        Some(address) => address,
                        None => return Ok(errno(12)),
                    }
                };
                if self
                    .cpu_mut()?
                    .mem_map(address, length, permissions)
                    .is_err()
                {
                    return Ok(errno(12));
                }
                if a[3] & 32 == 0 {
                    let bytes = match self.read_file_bytes(a[4], length, Some(a[5])) {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            let _ = self.cpu_mut()?.mem_unmap(address, length);
                            return file_error(error);
                        }
                    };
                    let n = bytes.len();
                    if self.write_bytes(address, &bytes[..n]).is_err() {
                        let _ = self.cpu_mut()?.mem_unmap(address, length);
                        return Ok(errno(14));
                    }
                }
                self.regions.push(Region {
                    start: address,
                    end: address + length,
                    shared: None,
                });
                address
            }
            226 => {
                // `mprotect` takes guest-controlled arguments. Linux strips
                // `PROT_GROWSDOWN`/`GROWSUP` and ignores other unknown bits
                // before using the value; Unicorn rejects a permission word
                // carrying them. It also rejects an unaligned address or a
                // range wrapping the address space with EINVAL, treats a zero
                // length as a successful no-op, and reports unmapped pages as
                // ENOMEM. Leaking the Unicorn error here would abort the whole
                // emulation instead of returning.
                let length = page_up(a[1]);
                if page_down(a[0]) != a[0] || a[0].checked_add(length).is_none() {
                    return Ok(errno(22));
                }
                if length == 0 {
                    return Ok(0);
                }
                let permissions = Prot(a[2] as u32 & PROT_MASK);
                if self.protect(a[0], length, permissions).is_err() {
                    return Ok(errno(12));
                }
                0
            }
            29 => self.ioctl(a[0], a[1], a[2]),
            131 | 134 => 0,
            179 => self.sysinfo(a[0]),
            242 => errno(11),
            _ => {
                self.events.borrow_mut().emit(crate::Event::Warning {
                    message: format!(
                        "unsupported syscall {guest_nr} at {}, returning -ENOSYS",
                        self.location(pc)
                    ),
                });
                errno(38)
            }
        })
    }
    fn lowest_mmap_gap(&self, length: u64) -> Option<u64> {
        let mut cursor = crate::MMAP_START;
        let mut regions = self.cpu().ok()?.mem_regions().ok()?;
        regions.sort_unstable_by_key(|region| region.begin);
        for region in regions {
            if region.end < MMAP_START || region.begin >= MMAP_END {
                continue;
            }
            let begin = region.begin.max(MMAP_START);
            let end = region.end.saturating_add(1).min(MMAP_END);
            if begin > cursor && begin - cursor >= length {
                return Some(cursor);
            }
            cursor = cursor.max(end);
            if cursor.checked_add(length).is_none_or(|end| end > MMAP_END) {
                return None;
            }
        }
        (cursor.checked_add(length)? <= MMAP_END).then_some(cursor)
    }

    /// Unmap a range whatever its origin.
    ///
    /// Reserved for emulator-internal callers (`brk` shrink and checkpoint
    /// rewind), which know the pages belong to them. Guest-initiated syscalls
    /// must use [`Self::unmap_tracked`] instead.
    pub(super) fn unmap(&mut self, start: u64, size: u64) -> Result<()> {
        let end = start.saturating_add(size);
        for region in self.cpu()?.mem_regions()? {
            let lo = start.max(region.begin);
            let hi = end.min(region.end.saturating_add(1));
            if lo < hi {
                self.cpu_mut()?.mem_unmap(lo, hi - lo)?;
            }
        }
        let mut keep = Vec::new();
        for region in std::mem::take(&mut self.regions) {
            if region.end <= start || region.start >= end {
                keep.push(region);
            } else {
                let (left, right) = region.split_around(start, end);
                keep.extend(left);
                keep.extend(right);
            }
        }
        self.regions = keep;
        Ok(())
    }

    /// Unmap guest memory the emulator does not track.
    ///
    /// Only ranges recorded in `regions` (module segments and guest `mmap`s)
    /// are released. The host heap at `HOST_MALLOC_START`, the guest `brk`
    /// area and the guest stack are mapped outside that bookkeeping, so
    /// unmapping them would leave `heap`/`heap_end`/`brk`/`free_blocks`/
    /// `allocations` pointing at pages Unicorn no longer has mapped. A later
    /// `malloc` would then hand out an unmapped address and the guest would
    /// fault with `UC_ERR_READ_UNMAPPED`. Requests for those ranges are
    /// ignored, matching the common case of a guest allocator releasing memory
    /// it mapped itself; a `Warning` event is emitted so the case stays visible.
    pub(super) fn unmap_tracked(&mut self, start: u64, size: u64) -> Result<()> {
        // Fail before `regions` is taken: `cpu_mut` below can only fail on a
        // missing handle, and dropping the bookkeeping would be worse than
        // the syscall error.
        self.cpu()?;
        let end = start.saturating_add(size);
        let mut keep = Vec::new();
        let mut failure = None;
        let mut released = 0u64;
        for region in std::mem::take(&mut self.regions) {
            let lo = start.max(region.start);
            let hi = end.min(region.end);
            if lo >= hi {
                keep.push(region);
                continue;
            }
            match self.cpu_mut()?.mem_unmap(lo, hi - lo) {
                Ok(()) => {
                    released = released.saturating_add(hi - lo);
                    let (left, right) = region.split_around(lo, hi);
                    keep.extend(left);
                    keep.extend(right);
                }
                Err(error) => {
                    // Unicorn validates the whole range before unmapping, so a
                    // failure leaves the pages mapped: keep the region tracked.
                    failure.get_or_insert(error);
                    keep.push(region);
                }
            }
        }
        self.regions = keep;
        if let Some(error) = failure {
            return Err(error.into());
        }
        if released < size && self.has_mapped_overlap(start, end)? {
            self.events.borrow_mut().emit(crate::Event::Warning {
                message: format!(
                    "ignoring unmap of 0x{start:x}..0x{end:x}: pages are emulator-managed (heap, brk, stack or trampoline)"
                ),
            });
        }
        Ok(())
    }

    fn has_mapped_overlap(&self, start: u64, end: u64) -> Result<bool> {
        if start >= end {
            return Ok(false);
        }
        for region in self.cpu()?.mem_regions()? {
            if start < region.end.saturating_add(1) && region.begin < end {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether `start..end` contains a page Unicorn maps but `regions` does not
    /// record, i.e. emulator-managed memory (heap, `brk`, stack, trampoline).
    ///
    /// `MAP_FIXED` replaces the whole requested range, but those pages belong
    /// to the emulator and `unmap_tracked` deliberately leaves them alone, so
    /// the following `mem_map` would fail with the range half-released. Check
    /// first so the syscall is all-or-nothing.
    fn has_untracked_mapping(&self, start: u64, end: u64) -> Result<bool> {
        if start >= end {
            return Ok(false);
        }
        let mut tracked: Vec<(u64, u64)> = self
            .regions
            .iter()
            .filter_map(|region| {
                let lo = start.max(region.start);
                let hi = end.min(region.end);
                (lo < hi).then_some((lo, hi))
            })
            .collect();
        tracked.sort_unstable_by_key(|(lo, _)| *lo);
        let mut cursor = start;
        for (lo, hi) in tracked {
            if lo > cursor && self.has_mapped_overlap(cursor, lo)? {
                return Ok(true);
            }
            cursor = cursor.max(hi);
        }
        Ok(cursor < end && self.has_mapped_overlap(cursor, end)?)
    }
}
#[cfg(test)]
mod tests;
