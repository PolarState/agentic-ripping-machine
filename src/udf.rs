//! UDF filesystems in disc images (any version, incl. Blu-ray UDF 2.50) through libudfread, loaded at run time. (owner: capture worker)
//!
//! libudfread is the library libbluray uses; it reads in user space, so no loop device and no privileges.
//! It is opened with dlopen("libudfread.so.0") the first time it is needed, so the build needs no -dev package.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, anyhow, bail};
use serde::Serialize;

pub const SECTOR: u64 = 2048;
const CHUNK: usize = 8 << 20;
const DT_DIR: c_uint = 1;
const DT_REG: c_uint = 2;

#[repr(C)]
struct Dirent {
    d_type: c_uint,
    d_name: *const c_char,
}

/// The libudfread entry points, kept for the life of the process.
struct Lib {
    _lib: libloading::Library,
    init: unsafe extern "C" fn() -> *mut c_void,
    open: unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int,
    close: unsafe extern "C" fn(*mut c_void),
    opendir: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    readdir: unsafe extern "C" fn(*mut c_void, *mut Dirent) -> *mut Dirent,
    closedir: unsafe extern "C" fn(*mut c_void),
    file_open: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    file_size: unsafe extern "C" fn(*mut c_void) -> i64,
    file_read: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> isize,
    file_close: unsafe extern "C" fn(*mut c_void),
    file_lba: unsafe extern "C" fn(*mut c_void, u32) -> u32,
}

fn lib() -> anyhow::Result<&'static Lib> {
    static LIB: OnceLock<Result<Lib, String>> = OnceLock::new();
    LIB.get_or_init(|| load().map_err(|e| format!("{e:#}"))).as_ref().map_err(|e| anyhow!("{e}"))
}

fn load() -> anyhow::Result<Lib> {
    // SAFETY: loading a well-known C library whose initialisers have no preconditions; each symbol is given the
    // signature declared in udfread.h.
    unsafe {
        let l = libloading::Library::new("libudfread.so.0").context("cannot load libudfread.so.0")?;
        macro_rules! sym {
            ($name:literal) => {
                *l.get(concat!($name, "\0").as_bytes()).with_context(|| format!("libudfread: no {}", $name))?
            };
        }
        Ok(Lib {
            init: sym!("udfread_init"),
            open: sym!("udfread_open"),
            close: sym!("udfread_close"),
            opendir: sym!("udfread_opendir"),
            readdir: sym!("udfread_readdir"),
            closedir: sym!("udfread_closedir"),
            file_open: sym!("udfread_file_open"),
            file_size: sym!("udfread_file_size"),
            file_read: sym!("udfread_file_read"),
            file_close: sym!("udfread_file_close"),
            file_lba: sym!("udfread_file_lba"),
            _lib: l,
        })
    }
}

/// An open UDF filesystem in an image file.
pub struct Image {
    lib: &'static Lib,
    udf: *mut c_void,
}

/// An open file in the image, closed on drop.
struct UdfFile<'a> {
    img: &'a Image,
    f: *mut c_void,
}

impl Drop for UdfFile<'_> {
    fn drop(&mut self) {
        // SAFETY: f came from udfread_file_open and is closed once.
        unsafe { (self.img.lib.file_close)(self.f) }
    }
}

impl UdfFile<'_> {
    fn size(&self) -> i64 {
        // SAFETY: an open file handle.
        unsafe { (self.img.lib.file_size)(self.f) }
    }
}

fn cstr(s: &str) -> anyhow::Result<CString> {
    CString::new(s).map_err(|_| anyhow!("path with a NUL byte: {s:?}"))
}

impl Image {
    pub fn open(path: &Path) -> anyhow::Result<Image> {
        let lib = lib()?;
        let p = cstr(&path.to_string_lossy())?;
        // SAFETY: udfread_init returns a fresh handle (or NULL); udfread_open takes it and a C path.
        unsafe {
            let udf = (lib.init)();
            if udf.is_null() {
                bail!("udfread_init failed");
            }
            if (lib.open)(udf, p.as_ptr()) < 0 {
                (lib.close)(udf);
                bail!("cannot read a UDF filesystem in {}", path.display());
            }
            Ok(Image { lib, udf })
        }
    }

    fn file(&self, path: &str) -> anyhow::Result<Option<UdfFile<'_>>> {
        let p = cstr(path)?;
        // SAFETY: an open filesystem handle and a C path.
        let f = unsafe { (self.lib.file_open)(self.udf, p.as_ptr()) };
        Ok((!f.is_null()).then_some(UdfFile { img: self, f }))
    }

    /// The disc sector (2048-byte block) holding byte `offset` of file `path`.
    pub fn lba(&self, path: &str, offset: u64) -> anyhow::Result<u32> {
        let f = self.file(path)?.ok_or_else(|| anyhow!("no file {path} in the image"))?;
        // SAFETY: an open file handle.
        Ok(unsafe { (self.lib.file_lba)(f.f, (offset / SECTOR) as u32) })
    }

    /// Where file `path` lies on the disc: (first sector, sectors) runs in file order (a file of `size` bytes).
    pub fn extents(&self, path: &str, size: u64) -> anyhow::Result<Vec<(u64, u64)>> {
        let f = self.file(path)?.ok_or_else(|| anyhow!("no file {path} in the image"))?;
        let mut out: Vec<(u64, u64)> = Vec::new();
        for i in 0..size.div_ceil(SECTOR) {
            // SAFETY: an open file handle.
            let lba = unsafe { (self.lib.file_lba)(f.f, i as u32) } as u64;
            if lba == 0 {
                bail!("{path}: no disc sector for block {i}");
            }
            match out.last_mut() {
                Some(last) if last.0 + last.1 == lba => last.1 += 1,
                _ => out.push((lba, 1)),
            }
        }
        Ok(out)
    }

    /// Every file as (path, size), depth first, in directory order. Size -1: the file would not open.
    pub fn walk(&self) -> anyhow::Result<Vec<(String, i64)>> {
        let mut out = Vec::new();
        self.walk_into("/", &mut out)?;
        Ok(out)
    }

    fn walk_into(&self, path: &str, out: &mut Vec<(String, i64)>) -> anyhow::Result<()> {
        let p = cstr(path)?;
        let mut entries = Vec::new();
        // SAFETY: opendir/readdir/closedir on an open filesystem; d_name points into the dir handle and is copied
        // before the next readdir.
        unsafe {
            let d = (self.lib.opendir)(self.udf, p.as_ptr());
            if d.is_null() {
                return Ok(());
            }
            let mut ent = Dirent { d_type: 0, d_name: std::ptr::null() };
            while !(self.lib.readdir)(d, &mut ent).is_null() {
                if ent.d_name.is_null() {
                    continue;
                }
                let name = CStr::from_ptr(ent.d_name).to_string_lossy().into_owned();
                if name != "." && name != ".." {
                    entries.push((ent.d_type, name));
                }
            }
            (self.lib.closedir)(d);
        }
        for (typ, name) in entries {
            let p = format!("{}/{name}", path.trim_end_matches('/'));
            if typ == DT_DIR {
                self.walk_into(&p, out)?;
            } else if typ == DT_REG {
                let size = self.file(&p)?.map(|f| f.size()).unwrap_or(-1);
                out.push((p, size));
            }
        }
        Ok(())
    }

    /// The first `max` bytes (or all) of file `path`.
    pub fn read(&self, path: &str, max: usize) -> anyhow::Result<Vec<u8>> {
        let f = self.file(path)?.ok_or_else(|| anyhow!("no file {path} in the image"))?;
        let mut out = vec![0u8; max.min(f.size().max(0) as usize)];
        let mut got = 0usize;
        while got < out.len() {
            // SAFETY: out has out.len() - got writable bytes from got.
            let n = unsafe { (self.lib.file_read)(f.f, out[got..].as_mut_ptr().cast(), out.len() - got) };
            if n < 0 {
                bail!("read error in {path} at {got}");
            }
            if n == 0 {
                break;
            }
            got += n as usize;
        }
        out.truncate(got);
        Ok(out)
    }

    /// Copy file `path` out of the image to `dst` (parents made); returns the bytes copied.
    pub fn copy(&self, path: &str, dst: &Path) -> anyhow::Result<u64> {
        let f = self.file(path)?.ok_or_else(|| anyhow!("no file {path} in the image"))?;
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = File::create(dst).with_context(|| format!("{}", dst.display()))?;
        let mut buf = vec![0u8; CHUNK];
        let mut total = 0u64;
        loop {
            // SAFETY: buf has CHUNK writable bytes.
            let n = unsafe { (self.lib.file_read)(f.f, buf.as_mut_ptr().cast(), CHUNK) };
            if n < 0 {
                bail!("read error in {path} at {total}");
            }
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n as usize])?;
            total += n as u64;
        }
        Ok(total)
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: the handle from udfread_init, closed once; files borrow the Image so are closed before.
        unsafe { (self.lib.close)(self.udf) }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Extracted {
    pub files: usize,
    pub bytes: u64,
    pub skipped: Vec<String>,
}

/// Copy the image's files into `out`. `only`: just these paths. With `skip_larger`, `only` instead lists files
/// copied whatever their size, and other files over that size are left out (e.g. every stream file but one).
pub fn extract(image: &Path, out: &Path, only: Option<&[String]>, skip_larger: Option<u64>) -> anyhow::Result<Extracted> {
    let img = Image::open(image)?;
    let only = only.unwrap_or(&[]);
    let mut res = Extracted { files: 0, bytes: 0, skipped: Vec::new() };
    for (p, size) in img.walk()? {
        let listed = only.contains(&p);
        match skip_larger {
            Some(max) if size > max as i64 && !listed => {
                res.skipped.push(p);
                continue;
            }
            None if !only.is_empty() && !listed => continue,
            _ => {}
        }
        img.copy(&p, &out.join(p.trim_start_matches('/')))?;
        res.files += 1;
        res.bytes += size.max(0) as u64;
    }
    Ok(res)
}

/// `udf list IMAGE` | `udf extract IMAGE OUT [--only PATH ...] [--skip-larger BYTES]` | `udf lba IMAGE PATH OFFSET`
pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let usage = "udf list IMAGE | extract IMAGE OUT [--only PATH ...] [--skip-larger BYTES] | lba IMAGE PATH OFFSET";
    match args {
        [cmd, image, path, offset] if cmd == "lba" => {
            println!("{}", Image::open(Path::new(image))?.lba(path, offset.parse()?)?);
            Ok(())
        }
        [cmd, image] if cmd == "list" => {
            let img = Image::open(Path::new(image))?;
            let mut so = std::io::stdout().lock();
            for (p, s) in img.walk()? {
                writeln!(so, "{s} {p}")?;
            }
            Ok(())
        }
        [cmd, image, out, rest @ ..] if cmd == "extract" => {
            let (mut only, mut skip) = (Vec::new(), None);
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--only" => only.push(it.next().ok_or_else(|| anyhow!("--only needs a path"))?.clone()),
                    "--skip-larger" => skip = Some(it.next().ok_or_else(|| anyhow!("--skip-larger needs bytes"))?.parse()?),
                    _ => bail!("usage: {usage}"),
                }
            }
            let only = (!only.is_empty()).then_some(only.as_slice());
            let r = extract(Path::new(image), Path::new(out), only, skip)?;
            println!("{}", serde_json::to_string(&r)?);
            Ok(())
        }
        _ => bail!("usage: {usage}"),
    }
}
