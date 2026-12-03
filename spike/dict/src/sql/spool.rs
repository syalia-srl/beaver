//! Temporary storage for unread rows of a write statement that must finish.
use super::SqlParam;
use std::io::{self, Read, Seek, Write};

pub(super) struct Spool {
    reader: io::BufReader<File>,
    rows: u64,
}

pub(super) fn write_row(file: &mut impl Write, row: Vec<SqlParam>) -> io::Result<()> {
    for value in row {
        let (tag, bytes) = match &value {
            SqlParam::Null => (0, &[][..]),
            SqlParam::Integer(value) => (1, &value.to_le_bytes()[..]),
            SqlParam::Real(value) => (2, &value.to_le_bytes()[..]),
            SqlParam::Text(value) => (3, value.as_bytes()),
            SqlParam::Blob(value) => (4, value.as_slice()),
        };
        file.write_all(&[tag])?;
        if tag >= 3 {
            file.write_all(&(bytes.len() as u64).to_le_bytes())?;
        }
        file.write_all(bytes)?;
    }
    Ok(())
}

impl Spool {
    pub(super) fn new(mut file: File, rows: u64) -> io::Result<Self> {
        file.rewind()?;
        Ok(Self {
            reader: io::BufReader::new(file),
            rows,
        })
    }

    pub(super) fn next(&mut self, columns: usize) -> io::Result<Option<Vec<SqlParam>>> {
        if self.rows == 0 {
            return Ok(None);
        }
        let mut row = Vec::with_capacity(columns);
        for _ in 0..columns {
            let mut tag = [0];
            self.reader.read_exact(&mut tag)?;
            let mut word = [0; 8];
            if tag[0] != 0 {
                self.reader.read_exact(&mut word)?;
            }
            row.push(match tag[0] {
                0 => SqlParam::Null,
                1 => SqlParam::Integer(i64::from_le_bytes(word)),
                2 => SqlParam::Real(f64::from_le_bytes(word)),
                kind @ (3 | 4) => {
                    let mut bytes = vec![0; u64::from_le_bytes(word) as usize];
                    self.reader.read_exact(&mut bytes)?;
                    if kind == 3 {
                        SqlParam::Text(String::from_utf8(bytes).map_err(io::Error::other)?)
                    } else {
                        SqlParam::Blob(bytes)
                    }
                }
                _ => return Err(io::Error::other("invalid SQL spool value")),
            });
        }
        self.rows -= 1;
        Ok(Some(row))
    }

    pub(super) fn has_rows(&self) -> bool {
        self.rows != 0
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) use native::{File, temporary};

#[cfg(not(target_arch = "wasm32"))]
mod native {
    pub(in crate::sql) use std::fs::File;
    use std::io;

    pub(in crate::sql) fn temporary() -> io::Result<File> {
        tempfile::tempfile()
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) use wasm::{File, temporary};

#[cfg(target_arch = "wasm32")]
mod wasm {
    use rusqlite::ffi;
    use std::io::{self, Read, Seek, SeekFrom, Write};

    pub(in crate::sql) struct File {
        storage: Vec<usize>,
        position: i64,
        length: i64,
    }

    // WASM is single-threaded, and the cursor state serializes access.
    impl File {
        fn ptr(&mut self) -> *mut ffi::sqlite3_file {
            self.storage.as_mut_ptr().cast()
        }
    }

    fn checked(code: i32) -> io::Result<()> {
        if code == ffi::SQLITE_OK {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "SQLite temporary file error {code}"
            )))
        }
    }

    pub(in crate::sql) fn temporary() -> io::Result<File> {
        unsafe {
            let vfs = ffi::sqlite3_vfs_find(std::ptr::null());
            let size = (*vfs).szOsFile as usize;
            let mut file = File {
                storage: vec![0; size.div_ceil(std::mem::size_of::<usize>())],
                position: 0,
                length: 0,
            };
            let flags = ffi::SQLITE_OPEN_READWRITE
                | ffi::SQLITE_OPEN_CREATE
                | ffi::SQLITE_OPEN_EXCLUSIVE
                | ffi::SQLITE_OPEN_DELETEONCLOSE
                | ffi::SQLITE_OPEN_TEMP_DB;
            checked((*vfs).xOpen.unwrap()(
                vfs,
                std::ptr::null(),
                file.ptr(),
                flags,
                std::ptr::null_mut(),
            ))?;
            Ok(file)
        }
    }

    impl Write for File {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let size = bytes.len().min(i32::MAX as usize);
            let file = self.ptr();
            unsafe {
                checked((*(*file).pMethods).xWrite.unwrap()(
                    file,
                    bytes.as_ptr().cast(),
                    size as i32,
                    self.position,
                ))?;
            }
            self.position += size as i64;
            self.length = self.length.max(self.position);
            Ok(size)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for File {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let remaining = (self.length - self.position).max(0).min(i32::MAX as i64);
            let size = bytes.len().min(remaining as usize);
            if size != 0 {
                let file = self.ptr();
                unsafe {
                    checked((*(*file).pMethods).xRead.unwrap()(
                        file,
                        bytes.as_mut_ptr().cast(),
                        size as i32,
                        self.position,
                    ))?;
                }
                self.position += size as i64;
            }
            Ok(size)
        }
    }

    impl Seek for File {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            let offset = match position {
                SeekFrom::Start(offset) => i64::try_from(offset).ok(),
                SeekFrom::Current(offset) => self.position.checked_add(offset),
                SeekFrom::End(offset) => self.length.checked_add(offset),
            }
            .filter(|&offset| offset >= 0)
            .ok_or_else(|| io::Error::other("invalid SQL spool offset"))?;
            self.position = offset;
            Ok(offset as u64)
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            let file = self.ptr();
            unsafe {
                if let Some(methods) = (*file).pMethods.as_ref() {
                    methods.xClose.unwrap()(file);
                }
            }
        }
    }
}
