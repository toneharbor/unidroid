use crate::{CpuData, Emulator, Region, Result, arch::Architecture, page_down, page_up};
use unicorn_engine::{
    RegisterARM, UcHookId, Unicorn,
    unicorn_const::{HookType, MemType, Prot, uc_error},
};

impl Region {
    pub(super) fn split_around(self, start: u64, end: u64) -> (Option<Self>, Option<Self>) {
        let left = (self.start < start).then(|| Self {
            end: start,
            ..self.clone()
        });
        let right = (end < self.end).then_some(Self { start: end, ..self });
        (left, right)
    }
}

impl Emulator {
    pub(crate) fn memory_hook(
        &mut self,
        kind: HookType,
        begin: u64,
        end: u64,
        mut callback: impl FnMut(&mut Unicorn<'_, CpuData>, MemType, u64, usize, i64) -> bool + 'static,
    ) -> Result<UcHookId> {
        let arm32 = self.architecture() == Architecture::Arm32;
        Ok(self.cpu_mut()?.add_mem_hook(
            kind,
            begin,
            end,
            move |cpu, kind, address, size, value| {
                // Store hooks receive the source register, including bits beyond
                // a narrow store. Expose only the bytes actually transferred.
                let value = ((value as u64) & (u64::MAX >> (64 - size * 8))) as i64;
                let result = callback(cpu, kind, address, size, value);
                if arm32 {
                    // Unicorn 2.1.5 restores PC and IT bits before memory callbacks.
                    // Translated Thumb code tracks IT locally and only writes back
                    // nonzero state at a block exit. Clear the callback's restored
                    // bits so a completed IT block cannot predicate the next block.
                    // A partial IT block or a fault restores its own state on exit.
                    let cpsr = cpu.reg_read(RegisterARM::CPSR).expect("status register");
                    if cpsr & 0x0600_fc00 != 0 {
                        cpu.reg_write(RegisterARM::CPSR, cpsr & !0x0600_fc00)
                            .expect("status register");
                    }
                }
                result
            },
        )?)
    }

    pub fn malloc(&mut self, size: usize) -> Result<u64> {
        self.cpu()?;
        let size = (size.max(1) as u64 + 15) & !15;
        let address = if let Some(index) = self
            .free_blocks
            .iter()
            .position(|(_, block)| *block >= size)
        {
            let (address, block) = self.free_blocks.remove(index);
            if block > size {
                self.free_blocks.push((address + size, block - size));
            }
            address
        } else {
            let address = self.heap;
            // Commit the bump only after the page range is mapped, so a failed
            // mem_map cannot leave `heap` past `heap_end` on unmapped memory.
            let heap = self.heap.checked_add(size).ok_or(uc_error::NOMEM)?;
            if heap > self.heap_end {
                let end = page_up(heap);
                let start = self.heap_end;
                self.cpu_mut()?
                    .mem_map(start, end - start, Prot::READ | Prot::WRITE)?;
                self.heap_end = end;
            }
            self.heap = heap;
            self.heap_high_water = self.heap_high_water.max(self.heap);
            address
        };
        self.allocations.insert(address, size);
        Ok(address)
    }
    pub fn free(&mut self, ptr: u64) {
        let Some(size) = self.allocations.remove(&ptr) else {
            return;
        };
        self.free_blocks.push((ptr, size));
        self.free_blocks
            .sort_unstable_by_key(|(address, _)| *address);
        let mut merged = Vec::with_capacity(self.free_blocks.len());
        for (address, size) in self.free_blocks.drain(..) {
            if let Some((last, length)) = merged.last_mut()
                && *last + *length == address
            {
                *length += size;
                continue;
            }
            merged.push((address, size));
        }
        self.free_blocks = merged;
    }
    pub fn heap_high_water_mark(&self) -> u64 {
        self.heap_high_water
    }
    pub fn new_cstring(&mut self, value: &str) -> Result<u64> {
        let ptr = self.malloc(value.len() + 1)?;
        self.write_bytes(ptr, value.as_bytes())?;
        self.write_bytes(ptr + value.len() as u64, &[0])?;
        Ok(ptr)
    }
    pub fn read_bytes(&self, address: u64, size: usize) -> Result<Vec<u8>> {
        Ok(self.cpu()?.mem_read_as_vec(address, size)?)
    }
    pub fn write_bytes(&mut self, address: u64, bytes: &[u8]) -> Result<()> {
        // Unicorn's host write API bypasses guest permissions. Never let it
        // write through a read-only host mmap; guest mprotect privatizes first.
        if self.regions.iter().any(|r| {
            r.shared.is_some() && address < r.end && address + bytes.len() as u64 > r.start
        }) {
            return Err(uc_error::WRITE_PROT.into());
        }
        self.cpu_mut()?.mem_write(address, bytes)?;
        if !bytes.is_empty() {
            self.cpu_mut()?
                .ctl_remove_cache(address, address + bytes.len() as u64)?;
        }
        Ok(())
    }
    /// Write guest code, privatizing a shared read-only mapping first.
    ///
    /// A segment mapped through `mem_map_ptr` shares its pages with the host
    /// image, so `write_bytes` refuses to touch it. This entry point copies the
    /// pages out the way a guest `mprotect` would, keeping the original
    /// permissions and adding `WRITE`, then writes.
    pub fn write_code(&mut self, address: u64, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let end = address
            .checked_add(bytes.len() as u64)
            .ok_or(uc_error::NOMEM)?;
        let pages: Vec<(u64, u64)> = self
            .regions
            .iter()
            .filter(|region| region.shared.is_some() && address < region.end && end > region.start)
            .map(|region| {
                (
                    page_down(address.max(region.start)),
                    page_up(end.min(region.end)),
                )
            })
            .collect();
        for (start, stop) in pages {
            // A write may span shared regions or a range a guest mprotect split,
            // so privatize each mapped chunk with its own permissions.
            let mut cursor = start;
            while cursor < stop {
                let mapped = self
                    .cpu()?
                    .mem_regions()?
                    .into_iter()
                    .find(|region| region.begin <= cursor && cursor <= region.end)
                    .ok_or(uc_error::WRITE_PROT)?;
                let chunk_end = stop.min(mapped.end.saturating_add(1));
                let permissions = Prot(mapped.perms | Prot::WRITE.0);
                self.protect(cursor, chunk_end - cursor, permissions)?;
                cursor = chunk_end;
            }
        }
        self.write_bytes(address, bytes)
    }
    pub(super) fn read_u64(&self, address: u64) -> Result<u64> {
        Ok(u64::from_le_bytes(
            self.read_bytes(address, 8)?.try_into().unwrap(),
        ))
    }
    pub(super) fn write_u64(&mut self, address: u64, value: u64) -> Result<()> {
        self.write_bytes(address, &value.to_le_bytes())
    }
    pub(super) fn cstring(&self, address: u64) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.read_cstring_bytes(address)?).into_owned())
    }
    pub(super) fn read_cstring_bytes(&self, address: u64) -> Result<Vec<u8>> {
        let page_size = self.cpu()?.ctl_get_page_size()? as u64;
        let mut value = Vec::new();
        let mut p = address;
        loop {
            let size = (page_size - p % page_size) as usize;
            let bytes = self.read_bytes(p, size)?;
            let length = bytes
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(bytes.len());
            value.extend_from_slice(&bytes[..length]);
            if length < bytes.len() {
                return Ok(value);
            }
            p += size as u64;
        }
    }
    pub(super) fn protect(&mut self, start: u64, size: u64, permissions: Prot) -> Result<()> {
        let end = start.saturating_add(page_up(size));
        let mut regions = Vec::new();
        let mut failure = None;
        for region in std::mem::take(&mut self.regions) {
            let lo = start.max(region.start);
            let hi = end.min(region.end);
            if lo < hi && region.shared.is_some() && permissions.0 & Prot::WRITE.0 != 0 {
                // A shared mapping loses its host backing once written, so its
                // pages are copied into a private mapping first. Any failure
                // must not abort the loop: `regions` is already taken and
                // dropping it would leave every later `write_bytes`/`munmap`
                // unable to find the shared segments.
                let outcome = self
                    .read_bytes(lo, (hi - lo) as usize)
                    .and_then(|bytes| self.copy_private(lo, hi, permissions, &bytes));
                match outcome {
                    Ok(()) => {
                        let (left, right) = region.split_around(lo, hi);
                        regions.extend(left);
                        regions.push(Region {
                            start: lo,
                            end: hi,
                            shared: None,
                        });
                        regions.extend(right);
                    }
                    Err(error) => {
                        failure.get_or_insert(error);
                        regions.push(region);
                    }
                }
            } else {
                regions.push(region);
            }
        }
        self.regions = regions;
        if let Some(error) = failure {
            return Err(error);
        }
        self.cpu_mut()?
            .mem_protect(start, end - start, permissions)?;
        Ok(())
    }

    fn copy_private(&mut self, lo: u64, hi: u64, permissions: Prot, bytes: &[u8]) -> Result<()> {
        self.cpu_mut()?.mem_unmap(lo, hi - lo)?;
        self.cpu_mut()?.mem_map(lo, hi - lo, permissions)?;
        self.write_bytes(lo, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Architecture, PAGE, Region, SharedMapping};
    use unicorn_engine::unicorn_const::Prot;

    #[test]
    fn write_code_privatizes_shared_read_only_pages() -> Result<()> {
        let mut emu = Emulator::builder().build()?;
        let module = emu.load_library("rootfs/lib64/libc.so")?;
        let image = emu.modules[module.0].image.clone();
        let address = 0x3000_0000;
        unsafe {
            emu.cpu_mut()?.mem_map_ptr(
                address,
                PAGE,
                Prot::READ | Prot::EXEC,
                image.bytes.as_ptr().cast_mut().cast(),
            )?;
        }
        emu.regions.push(Region {
            start: address,
            end: address + PAGE,
            shared: Some(SharedMapping {
                image: image.clone(),
                start: address,
                file_offset: 0,
            }),
        });
        let host = image.bytes[..4].to_vec();
        let error = emu.write_bytes(address, &[0xaa; 4]).unwrap_err();
        assert!(error.to_string().contains("WRITE_PROT"), "{error}");
        emu.write_code(address, &[0xbb; 4])?;
        assert_eq!(emu.read_bytes(address, 4)?, [0xbb; 4]);
        assert_eq!(image.bytes[..4], host[..]);
        let region = emu
            .regions
            .iter()
            .find(|region| region.start == address)
            .unwrap();
        assert!(region.shared.is_none());
        let mapped = emu
            .cpu()?
            .mem_regions()?
            .into_iter()
            .find(|region| region.begin == address)
            .unwrap();
        assert_eq!(mapped.perms & Prot::EXEC.0, Prot::EXEC.0);
        emu.write_code(address, &0xd65f03c0u32.to_le_bytes())?;
        assert_eq!(emu.call_function(address, &[])?, 0);
        Ok(())
    }

    #[test]
    fn write_code_privatizes_across_a_shared_region_boundary() -> Result<()> {
        let mut emu = Emulator::builder().build()?;
        let module = emu.load_library("rootfs/lib64/libc.so")?;
        let image = emu.modules[module.0].image.clone();
        let first = 0x3000_0000;
        for (address, offset) in [(first, 0), (first + PAGE, PAGE as usize)] {
            unsafe {
                emu.cpu_mut()?.mem_map_ptr(
                    address,
                    PAGE,
                    Prot::READ | Prot::EXEC,
                    image.bytes.as_ptr().add(offset).cast_mut().cast(),
                )?;
            }
            emu.regions.push(Region {
                start: address,
                end: address + PAGE,
                shared: Some(SharedMapping {
                    image: image.clone(),
                    start: address,
                    file_offset: offset,
                }),
            });
        }
        let host = image.bytes[..2 * PAGE as usize].to_vec();
        let tail = first + PAGE - 2;
        assert!(emu.write_bytes(tail, &[0xcc; 4]).is_err());
        emu.write_code(tail, &[0xcc; 4])?;
        assert_eq!(emu.read_bytes(tail, 4)?, [0xcc; 4]);
        assert_eq!(image.bytes[..2 * PAGE as usize], host[..]);
        for address in [first, first + PAGE] {
            let region = emu
                .regions
                .iter()
                .find(|region| region.start == address)
                .unwrap();
            assert!(region.shared.is_none());
        }
        assert!(emu.write_code(tail, &[]).is_ok());
        Ok(())
    }

    #[test]
    fn cstring_reads_across_page_boundaries() -> Result<()> {
        for arch in [Architecture::Arm32, Architecture::Arm64] {
            let mut emu = Emulator::builder().build()?;
            emu.setup_cpu(arch)?;

            let last = 0x3000_0000;
            emu.cpu_mut()?
                .mem_map(last, PAGE, Prot::READ | Prot::WRITE)?;
            emu.write_bytes(last + PAGE - 2, b"x\0")?;
            assert_eq!(emu.cstring(last + PAGE - 2)?, "x");

            let cross = 0x3000_2000;
            emu.cpu_mut()?
                .mem_map(cross, 2 * PAGE, Prot::READ | Prot::WRITE)?;
            emu.write_bytes(cross + PAGE - 2, b"abc\0")?;
            assert_eq!(emu.cstring(cross + PAGE - 2)?, "abc");

            let partial = 0x3000_7000;
            emu.cpu_mut()?
                .mem_map(partial, PAGE, Prot::READ | Prot::WRITE)?;
            emu.write_bytes(partial, b"x\0")?;
            emu.cpu_mut()?.mem_unmap(partial + 0x400, 0xc00)?;
            assert_eq!(emu.cstring(partial)?, "x");

            let missing = 0x3000_5000;
            emu.cpu_mut()?
                .mem_map(missing, PAGE, Prot::READ | Prot::WRITE)?;
            emu.write_bytes(missing + PAGE - 3, b"abc")?;
            let error = emu.cstring(missing + PAGE - 3).unwrap_err().to_string();
            assert_eq!(error, "Invalid memory read (UC_ERR_READ_UNMAPPED)");
        }
        Ok(())
    }

    #[test]
    fn protect_failure_keeps_shared_regions_tracked() -> Result<()> {
        let mut emu = Emulator::builder().build()?;
        let module = emu.load_library("rootfs/lib64/libc.so")?;
        let image = emu.modules[module.0].image.clone();
        let address = 0x3100_0000;
        unsafe {
            emu.cpu_mut()?.mem_map_ptr(
                address,
                PAGE,
                Prot::READ | Prot::EXEC,
                image.bytes.as_ptr().cast_mut().cast(),
            )?;
        }
        // The record spans two pages while only the first is mapped, so the
        // copy-out read fails halfway.
        emu.regions.push(Region {
            start: address,
            end: address + 2 * PAGE,
            shared: Some(SharedMapping {
                image: image.clone(),
                start: address,
                file_offset: 0,
            }),
        });
        // `regions` is taken before the loop, so a failure there must not drop
        // the bookkeeping: every later `write_bytes`/`munmap` needs it.
        assert!(
            emu.protect(address, 2 * PAGE, Prot::READ | Prot::WRITE)
                .is_err()
        );
        let tracked = |emu: &Emulator| {
            emu.regions
                .iter()
                .find(|region| region.start == address)
                .cloned()
                .unwrap()
        };
        let region = tracked(&emu);
        assert_eq!((region.start, region.end), (address, address + 2 * PAGE));
        assert!(region.shared.is_some());
        // The surviving record is still usable: map the second page and the
        // same protect privatizes both.
        unsafe {
            emu.cpu_mut()?.mem_map_ptr(
                address + PAGE,
                PAGE,
                Prot::READ | Prot::EXEC,
                image.bytes.as_ptr().cast_mut().cast(),
            )?;
        }
        emu.protect(address, 2 * PAGE, Prot::READ | Prot::WRITE)?;
        let region = tracked(&emu);
        assert_eq!((region.start, region.end), (address, address + 2 * PAGE));
        assert!(region.shared.is_none());
        Ok(())
    }
}
