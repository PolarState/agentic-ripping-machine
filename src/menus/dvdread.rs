//! A DVD image's IFOs and menu VOBs through libdvdread (loaded at run time), CSS descrambled by libdvdcss.
//!
//! libdvdcss takes its key cache from the environment (DVDCSS_CACHE) when a disc is opened, and the MCP server
//! answers tool calls on threads, so the reading is done in a child process (`disc-ripper menus serve ISO`) with
//! its own environment: the parent asks for IFOs and menu sectors over a pipe. A crash in libdvdread on a damaged
//! image then costs the one tool call, not the server.
//!
//! Protocol, one request a line on the child's stdin: `ifo N` (N 0 = VIDEO_TS.IFO, else VTS_NN_0.IFO), `size N`
//! (sectors in the menu VOB VIDEO_TS.VOB / VTS_NN_0.VOB), `read N SECTOR COUNT` (menu VOB sectors, descrambled).
//! Each answer is a status byte (0 ok, 1 error), a little-endian u32 length and that many bytes (the data, or
//! the error message).

use std::ffi::{CString, c_char, c_int, c_void};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use anyhow::{Context, anyhow, bail};

pub const SECTOR: usize = 2048;
/// The most sectors one `read` may ask for (8 MB).
const MAX_READ: usize = 4096;

const DVD_READ_INFO_FILE: c_int = 0;
const DVD_READ_MENU_VOBS: c_int = 2;

/// The libdvdread entry points.
struct Lib {
    _lib: libloading::Library,
    open: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    close: unsafe extern "C" fn(*mut c_void),
    open_file: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> *mut c_void,
    close_file: unsafe extern "C" fn(*mut c_void),
    read_blocks: unsafe extern "C" fn(*mut c_void, c_int, usize, *mut u8) -> isize,
    read_bytes: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> isize,
    file_size: unsafe extern "C" fn(*mut c_void) -> isize,
}

fn load() -> anyhow::Result<Lib> {
    // SAFETY: loading the system's libdvdread; each symbol gets the signature declared in dvd_reader.h.
    unsafe {
        let l = ["libdvdread.so.8", "libdvdread.so.7", "libdvdread.so"]
            .iter()
            .find_map(|n| libloading::Library::new(*n).ok())
            .ok_or_else(|| anyhow!("cannot load libdvdread (libdvdread.so.8)"))?;
        macro_rules! sym {
            ($name:literal) => {
                *l.get(concat!($name, "\0").as_bytes()).with_context(|| format!("libdvdread: no {}", $name))?
            };
        }
        Ok(Lib {
            open: sym!("DVDOpen"),
            close: sym!("DVDClose"),
            open_file: sym!("DVDOpenFile"),
            close_file: sym!("DVDCloseFile"),
            read_blocks: sym!("DVDReadBlocks"),
            read_bytes: sym!("DVDReadBytes"),
            file_size: sym!("DVDFileSize"),
            _lib: l,
        })
    }
}

/// An open DVD in the child.
struct Dvd {
    lib: Lib,
    dvd: *mut c_void,
}

impl Drop for Dvd {
    fn drop(&mut self) {
        // SAFETY: the handle from DVDOpen, closed once.
        unsafe { (self.lib.close)(self.dvd) }
    }
}

/// An open file of the DVD, closed on drop.
struct DvdFile<'a> {
    d: &'a Dvd,
    f: *mut c_void,
}

impl Drop for DvdFile<'_> {
    fn drop(&mut self) {
        // SAFETY: a handle from DVDOpenFile, closed once.
        unsafe { (self.d.lib.close_file)(self.f) }
    }
}

impl Dvd {
    fn open(iso: &Path) -> anyhow::Result<Dvd> {
        let lib = load()?;
        let p = CString::new(iso.to_string_lossy().as_bytes()).map_err(|_| anyhow!("path with a NUL byte"))?;
        // SAFETY: DVDOpen takes a C path and returns a handle or NULL.
        let dvd = unsafe { (lib.open)(p.as_ptr()) };
        if dvd.is_null() {
            bail!("libdvdread cannot open {} as a DVD", iso.display());
        }
        Ok(Dvd { lib, dvd })
    }

    fn file(&self, n: u32, domain: c_int) -> Option<DvdFile<'_>> {
        // SAFETY: an open reader; DVDOpenFile returns NULL when the file is not there.
        let f = unsafe { (self.lib.open_file)(self.dvd, n as c_int, domain) };
        (!f.is_null()).then_some(DvdFile { d: self, f })
    }

    fn ifo(&self, n: u32) -> anyhow::Result<Vec<u8>> {
        let f = self.file(n, DVD_READ_INFO_FILE).ok_or_else(|| anyhow!("no IFO {n}"))?;
        // SAFETY: an open file; DVDFileSize gives its length in sectors.
        let blocks = unsafe { (self.lib.file_size)(f.f) };
        if blocks <= 0 || blocks as usize > 1024 {
            bail!("IFO {n}: implausible size {blocks} sectors");
        }
        let mut buf = vec![0u8; blocks as usize * SECTOR];
        // SAFETY: buf has room for the whole file.
        let got = unsafe { (self.lib.read_bytes)(f.f, buf.as_mut_ptr().cast(), buf.len()) };
        if got < 0 {
            bail!("IFO {n}: read error");
        }
        buf.truncate(got as usize);
        Ok(buf)
    }

    fn menu_size(&self, n: u32) -> u64 {
        match self.file(n, DVD_READ_MENU_VOBS) {
            // SAFETY: an open file.
            Some(f) => unsafe { (self.lib.file_size)(f.f) }.max(0) as u64,
            None => 0,
        }
    }

    fn read(&self, n: u32, sector: u32, count: usize) -> anyhow::Result<Vec<u8>> {
        if count == 0 || count > MAX_READ {
            bail!("read of {count} sectors");
        }
        let f = self.file(n, DVD_READ_MENU_VOBS).ok_or_else(|| anyhow!("no menu VOB {n}"))?;
        let mut buf = vec![0u8; count * SECTOR];
        // SAFETY: buf holds count sectors.
        let got = unsafe { (self.lib.read_blocks)(f.f, sector as c_int, count, buf.as_mut_ptr()) };
        if got < 0 {
            bail!("menu VOB {n}: read error at sector {sector}");
        }
        buf.truncate(got as usize * SECTOR);
        Ok(buf)
    }
}

fn answer(out: &mut impl Write, res: anyhow::Result<Vec<u8>>) -> std::io::Result<()> {
    let (st, body) = match res {
        Ok(b) => (0u8, b),
        Err(e) => (1u8, format!("{e:#}").into_bytes()),
    };
    out.write_all(&[st])?;
    out.write_all(&(body.len() as u32).to_le_bytes())?;
    out.write_all(&body)?;
    out.flush()
}

/// `disc-ripper menus serve ISO`: answer requests on stdin until it closes.
pub fn serve(iso: &Path) -> anyhow::Result<()> {
    let dvd = Dvd::open(iso);
    let stdin = std::io::stdin().lock();
    let mut out = std::io::stdout().lock();
    for line in stdin.lines() {
        let line = line?;
        let w: Vec<&str> = line.split_whitespace().collect();
        let res = match (&dvd, w.as_slice()) {
            (Err(e), _) => Err(anyhow!("{e:#}")),
            (Ok(d), ["ifo", n]) => n.parse().map_err(anyhow::Error::from).and_then(|n| d.ifo(n)),
            (Ok(d), ["size", n]) => n.parse().map(|n| d.menu_size(n).to_le_bytes().to_vec()).map_err(anyhow::Error::from),
            (Ok(d), ["read", n, s, c]) => match (n.parse(), s.parse(), c.parse()) {
                (Ok(n), Ok(s), Ok(c)) => d.read(n, s, c),
                _ => Err(anyhow!("bad request {line:?}")),
            },
            _ => Err(anyhow!("bad request {line:?}")),
        };
        answer(&mut out, res)?;
    }
    Ok(())
}

/// Where a menu reader gets IFOs and descrambled menu sectors from.
pub trait Disc {
    /// The IFO of title set `n` (0: VIDEO_TS.IFO); None when there is none.
    fn ifo(&mut self, n: u32) -> anyhow::Result<Option<Vec<u8>>>;
    /// Sectors `sector..sector + count` of menu VOB `n` (fewer at its end).
    fn menu(&mut self, n: u32, sector: u32, count: usize) -> anyhow::Result<Vec<u8>>;
}

/// The child process reading one image.
pub struct Reader {
    child: Child,
    to: ChildStdin,
    from: BufReader<ChildStdout>,
}

impl Reader {
    /// Start a reader on `iso` with these environment variables (the CSS key cache).
    pub fn spawn(iso: &Path, env: &[(String, String)]) -> anyhow::Result<Reader> {
        let exe = std::env::current_exe().context("cannot find my own executable")?;
        let mut c = Command::new(exe);
        c.args(["menus", "serve"]).arg(iso).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        for (k, v) in env {
            c.env(k, v);
        }
        let mut child = c.spawn().context("cannot start the menu reader")?;
        let to = child.stdin.take().unwrap();
        let from = BufReader::new(child.stdout.take().unwrap());
        Ok(Reader { child, to, from })
    }

    fn ask(&mut self, req: &str) -> anyhow::Result<Result<Vec<u8>, String>> {
        writeln!(self.to, "{req}").context("the menu reader stopped")?;
        self.to.flush()?;
        let mut head = [0u8; 5];
        self.from.read_exact(&mut head).context("the menu reader stopped (libdvdread crashed?)")?;
        let len = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len];
        self.from.read_exact(&mut body)?;
        Ok(if head[0] == 0 { Ok(body) } else { Err(String::from_utf8_lossy(&body).into_owned()) })
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

impl Disc for Reader {
    fn ifo(&mut self, n: u32) -> anyhow::Result<Option<Vec<u8>>> {
        match self.ask(&format!("ifo {n}"))? {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.starts_with(&format!("no IFO {n}")) => Ok(None),
            Err(e) => bail!("{e}"),
        }
    }

    fn menu(&mut self, n: u32, sector: u32, count: usize) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(count * SECTOR);
        let mut at = sector;
        let mut left = count;
        while left > 0 {
            let k = left.min(MAX_READ);
            let b = self.ask(&format!("read {n} {at} {k}"))?.map_err(|e| anyhow!(e))?;
            let got = b.len() / SECTOR;
            out.extend_from_slice(&b);
            if got < k {
                break;
            }
            at += k as u32;
            left -= k;
        }
        Ok(out)
    }
}

/// A disc held in memory: IFOs and the menu sectors there are (tests, fixtures).
#[derive(Default)]
pub struct Memory {
    pub ifos: std::collections::BTreeMap<u32, Vec<u8>>,
    /// (title set, sector) -> one sector.
    pub sectors: std::collections::BTreeMap<(u32, u32), Vec<u8>>,
}

impl Disc for Memory {
    fn ifo(&mut self, n: u32) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.ifos.get(&n).cloned())
    }

    fn menu(&mut self, n: u32, sector: u32, count: usize) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        for s in sector..sector + count as u32 {
            match self.sectors.get(&(n, s)) {
                Some(b) => out.extend_from_slice(b),
                None => break,
            }
        }
        Ok(out)
    }
}
