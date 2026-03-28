// device.rs — Raw macOS block device access
//
// For /dev/rdiskN:  opens with O_RDONLY | O_NONBLOCK, then sets F_NOCACHE
//   via fcntl so sequential reads bypass the unified buffer cache entirely.
//   This avoids page-cache pollution on large cards and keeps throughput
//   consistent throughout the scan.
//
// For image files: plain File + seek, no special flags needed.

use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::unix::io::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

#[cfg(target_os = "macos")]
mod sys {
    pub const F_NOCACHE: libc::c_int = 48;   // macOS-specific fcntl command
    pub const DKIOCGETBLOCKCOUNT: libc::c_ulong = 0x40086419;
    pub const DKIOCGETBLOCKSIZE:  libc::c_ulong = 0x40046418;
}

pub struct RawDevice {
    file:   File,
    size:   u64,
    is_dev: bool,
}

impl RawDevice {
    pub fn open(path: &str) -> io::Result<Self> {
        let is_dev = path.starts_with("/dev/");

        // O_RDONLY | O_NONBLOCK so the kernel doesn't try to mount/buffer
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(if is_dev { libc::O_NONBLOCK } else { 0 })
            .open(path)?;

        #[cfg(target_os = "macos")]
        let size = if is_dev {
            unsafe {
                let fd = file.as_raw_fd();

                // Bypass the page cache for sequential block reads
                libc::fcntl(fd, sys::F_NOCACHE, 1);

                let mut count: u64 = 0;
                let mut bsize: u32 = 0;
                libc::ioctl(fd, sys::DKIOCGETBLOCKCOUNT, &mut count as *mut u64);
                libc::ioctl(fd, sys::DKIOCGETBLOCKSIZE,  &mut bsize as *mut u32);
                let sz = count * bsize as u64;
                if sz == 0 {
                    // fallback: lseek to end
                    libc::lseek(fd, 0, libc::SEEK_END) as u64
                } else {
                    sz
                }
            }
        } else {
            let mut f = file.try_clone()?;
            f.seek(SeekFrom::End(0))?
        };

        #[cfg(not(target_os = "macos"))]
        let size = {
            let mut f = file.try_clone()?;
            f.seek(SeekFrom::End(0))?
        };

        Ok(Self { file, size, is_dev })
    }

    #[inline]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Read `len` bytes from absolute byte offset `offset`.
    /// For raw devices, aligns to 512-byte sector boundaries.
    pub fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        if self.is_dev {
            const SECTOR: u64 = 512;
            let aligned_off = (offset / SECTOR) * SECTOR;
            let extra       = (offset - aligned_off) as usize;
            let aligned_len = ((extra + len + SECTOR as usize - 1)
                               / SECTOR as usize) * SECTOR as usize;

            let mut buf = vec![0u8; aligned_len];
            self.pread(aligned_off, &mut buf)?;
            buf.drain(..extra);
            buf.truncate(len);
            Ok(buf)
        } else {
            let mut buf = vec![0u8; len];
            self.pread(offset, &mut buf)?;
            Ok(buf)
        }
    }

    /// Low-level positioned read using pread(2) — avoids seeking a shared fd.
    fn pread(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
        let mut pos    = 0usize;
        let mut off    = offset as i64;
        while pos < buf.len() {
            let n = unsafe {
                libc::pread(
                    fd,
                    buf[pos..].as_mut_ptr() as *mut libc::c_void,
                    buf.len() - pos,
                    off,
                )
            };
            match n {
                -1 => return Err(io::Error::last_os_error()),
                0  => break,   // EOF
                n  => { pos += n as usize; off += n as i64; }
            }
        }
        Ok(())
    }

    /// Read a large region into a Vec without the sector-alignment overhead.
    /// Used by the carver which manages its own chunk boundaries.
    pub fn read_chunk(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        self.pread(offset, &mut buf)?;
        Ok(buf)
    }
}

// Share the device across rayon threads — pread(2) is thread-safe.
unsafe impl Sync for RawDevice {}
unsafe impl Send for RawDevice {}
