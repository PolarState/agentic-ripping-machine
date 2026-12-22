//! DVD virtual machine commands: decoded into a structure that both prints them (for the agent and the docs)
//! and runs them on a register set. Bit positions as in the DVD-Video command set (mpucoder's tables, libdvdnav's
//! decoder.c / vmcmd.c, which count bits from 63 = the first byte's top bit).

use std::fmt;

/// A command operand: a register (0-15 GPRM, 0x80 + n SPRM n) or an immediate value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Operand {
    Reg(u8),
    Imm(u16),
}

impl fmt::Display for Operand {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Operand::Reg(r) if r & 0x80 != 0 => write!(f, "s{}", r & 0x1f),
            Operand::Reg(r) => write!(f, "g{}", r & 0x0f),
            Operand::Imm(v) => write!(f, "{v}"),
        }
    }
}

/// Where a link or jump goes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Link {
    /// Link sub-instruction (1 TopCell, 2 NextCell, 3 PrevCell, 5 TopPG, 6 NextPG, 7 PrevPG, 9 TopPGC,
    /// 10 NextPGC, 11 PrevPGC, 12 GoUpPGC, 13 TailPGC, 16 RSM), with the button to highlight.
    Sub(u8, u8),
    PgcN(u16),
    PttN(u16, u8),
    PgN(u8, u8),
    CellN(u8, u8),
    Exit,
    JumpTT(u8),
    JumpVtsTT(u8),
    JumpVtsPtt(u8, u16),
    JumpFP,
    JumpVmgmMenu(u8),
    /// VTS, VTS title, menu kind.
    JumpVtsm(u8, u8, u8),
    JumpVmgmPgc(u16),
    CallFP,
    CallVmgmMenu(u8),
    CallVtsm(u8),
    CallVmgmPgc(u16),
}

fn sub_name(op: u8) -> &'static str {
    match op {
        0 => "NOP",
        1 => "LinkTopCell",
        2 => "LinkNextCell",
        3 => "LinkPrevCell",
        5 => "LinkTopPG",
        6 => "LinkNextPG",
        7 => "LinkPrevPG",
        9 => "LinkTopPGC",
        10 => "LinkNextPGC",
        11 => "LinkPrevPGC",
        12 => "LinkGoUpPGC",
        13 => "LinkTailPGC",
        16 => "RSM",
        _ => "Link?",
    }
}

pub fn menu_name(m: u8) -> String {
    super::ifo::menu_kind(m).map_or(format!("menu {m}"), |k| format!("{k} menu"))
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let btn = |b: &u8| if *b != 0 { format!(" (button {})", b) } else { String::new() };
        match self {
            Link::Sub(op, b) => write!(f, "{}{}", sub_name(*op), btn(b)),
            Link::PgcN(n) => write!(f, "LinkPGCN {n}"),
            Link::PttN(n, b) => write!(f, "LinkPTTN {n}{}", btn(b)),
            Link::PgN(n, b) => write!(f, "LinkPGN {n}{}", btn(b)),
            Link::CellN(n, b) => write!(f, "LinkCN {n}{}", btn(b)),
            Link::Exit => write!(f, "Exit"),
            Link::JumpTT(n) => write!(f, "JumpTT {n}"),
            Link::JumpVtsTT(n) => write!(f, "JumpVTS_TT {n}"),
            Link::JumpVtsPtt(n, p) => write!(f, "JumpVTS_PTT {n} chapter {p}"),
            Link::JumpFP => write!(f, "JumpSS FP"),
            Link::JumpVmgmMenu(m) => write!(f, "JumpSS VMGM {}", menu_name(*m)),
            Link::JumpVtsm(v, t, m) => write!(f, "JumpSS VTSM vts {v} title {t} {}", menu_name(*m)),
            Link::JumpVmgmPgc(n) => write!(f, "JumpSS VMGM PGC {n}"),
            Link::CallFP => write!(f, "CallSS FP"),
            Link::CallVmgmMenu(m) => write!(f, "CallSS VMGM {}", menu_name(*m)),
            Link::CallVtsm(m) => write!(f, "CallSS VTSM {}", menu_name(*m)),
            Link::CallVmgmPgc(n) => write!(f, "CallSS VMGM PGC {n}"),
        }
    }
}

/// A system-register setting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sys {
    /// Audio, subpicture, angle streams (each optional).
    Stn([Option<Operand>; 3]),
    NvTimer(Operand, u16),
    /// GPRM n = value, counter mode flag.
    GprmMode(u8, Operand, bool),
    Amx(Operand),
    HlButton(Operand),
}

/// Special (type 0) instructions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Special {
    Nop,
    Goto(u8),
    Break,
    SetTmpPml(u8, u8),
}

/// When a link happens relative to the compare.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Order {
    /// Compare, then set and link if true (types 0-3, 5).
    CondAll,
    /// Set always, then link if true (type 4).
    SetThenCond,
    /// Set if true, link always (type 6).
    CondSetAlwaysLink,
}

/// A decoded command.
#[derive(Debug, Clone, PartialEq)]
pub struct Cmd {
    pub raw: [u8; 8],
    /// Compare op (1 &, 2 ==, 3 !=, 4 >=, 5 >, 6 <=, 7 <) and operands.
    pub cond: Option<(u8, Operand, Operand)>,
    /// Set op (1 mov, 2 swp, 3 add, 4 sub, 5 mul, 6 div, 7 mod, 8 rnd, 9 and, 10 or, 11 xor), GPRM, source.
    pub set: Option<(u8, u8, Operand)>,
    pub sys: Option<Sys>,
    pub special: Option<Special>,
    pub link: Option<Link>,
    order: Order,
    pub valid: bool,
}

fn gb(v: u64, start: u32, count: u32) -> u32 {
    ((v >> (start + 1 - count)) & ((1u64 << count) - 1)) as u32
}

fn reg_or_data(v: u64, imm: bool, start: u32) -> Operand {
    if imm { Operand::Imm(gb(v, start, 16) as u16) } else { Operand::Reg(gb(v, start - 8, 8) as u8) }
}

fn link_sub(v: u64) -> Option<Link> {
    let op = gb(v, 4, 5) as u8;
    (op != 0 && op <= 0x10).then_some(Link::Sub(op, gb(v, 15, 6) as u8))
}

fn link_ins(v: u64) -> Option<Link> {
    match gb(v, 51, 4) {
        1 => link_sub(v),
        4 => Some(Link::PgcN(gb(v, 14, 15) as u16)),
        5 => Some(Link::PttN(gb(v, 9, 10) as u16, gb(v, 15, 6) as u8)),
        6 => Some(Link::PgN(gb(v, 6, 7) as u8, gb(v, 15, 6) as u8)),
        7 => Some(Link::CellN(gb(v, 7, 8) as u8, gb(v, 15, 6) as u8)),
        _ => None,
    }
}

fn jump_ins(v: u64) -> Option<Link> {
    Some(match gb(v, 51, 4) {
        1 => Link::Exit,
        2 => Link::JumpTT(gb(v, 22, 7) as u8),
        3 => Link::JumpVtsTT(gb(v, 22, 7) as u8),
        5 => Link::JumpVtsPtt(gb(v, 22, 7) as u8, gb(v, 41, 10) as u16),
        6 => match gb(v, 23, 2) {
            0 => Link::JumpFP,
            1 => Link::JumpVmgmMenu(gb(v, 19, 4) as u8),
            2 => Link::JumpVtsm(gb(v, 31, 8) as u8, gb(v, 39, 8) as u8, gb(v, 19, 4) as u8),
            _ => Link::JumpVmgmPgc(gb(v, 46, 15) as u16),
        },
        8 => match gb(v, 23, 2) {
            0 => Link::CallFP,
            1 => Link::CallVmgmMenu(gb(v, 19, 4) as u8),
            2 => Link::CallVtsm(gb(v, 19, 4) as u8),
            _ => Link::CallVmgmPgc(gb(v, 46, 15) as u16),
        },
        _ => return None,
    })
}

fn cond(op: u32, a: Operand, b: Operand) -> Option<(u8, Operand, Operand)> {
    (op != 0).then_some((op as u8, a, b))
}

/// Decode one command.
pub fn decode(raw: &[u8; 8]) -> Cmd {
    let v = u64::from_be_bytes(*raw);
    let op = gb(v, 54, 3);
    let mut c = Cmd { raw: *raw, cond: None, set: None, sys: None, special: None, link: None, order: Order::CondAll, valid: true };
    let if1 = || cond(op, Operand::Reg(gb(v, 39, 8) as u8), reg_or_data(v, gb(v, 55, 1) == 1, 31));
    let if2 = || cond(op, Operand::Reg(gb(v, 15, 8) as u8), Operand::Reg(gb(v, 7, 8) as u8));
    match gb(v, 63, 3) {
        0 => {
            c.cond = if1();
            c.special = Some(match gb(v, 51, 4) {
                0 => Special::Nop,
                1 => Special::Goto(gb(v, 7, 8) as u8),
                2 => Special::Break,
                3 => Special::SetTmpPml(gb(v, 11, 4) as u8, gb(v, 7, 8) as u8),
                _ => {
                    c.valid = false;
                    Special::Nop
                }
            });
        }
        1 => {
            if gb(v, 60, 1) == 1 {
                c.cond = if2();
                c.link = jump_ins(v);
            } else {
                c.cond = if1();
                c.link = link_ins(v);
            }
            c.valid = c.link.is_some() || gb(v, 51, 4) == 0;
        }
        2 => {
            c.cond = if2();
            let imm = gb(v, 60, 1) == 1;
            c.sys = match gb(v, 59, 4) {
                1 => {
                    let mut s = [None; 3];
                    for (i, slot) in s.iter_mut().enumerate() {
                        let byte = 2 + i as u32 + 1; // flags in bytes 3, 4, 5
                        let top = 63 - byte * 8;
                        if gb(v, top, 1) == 1 {
                            *slot = Some(if imm { Operand::Imm(gb(v, top - 1, 7) as u16) } else { Operand::Reg(gb(v, top - 4, 4) as u8) });
                        }
                    }
                    Some(Sys::Stn(s))
                }
                2 => Some(Sys::NvTimer(reg_or_data(v, imm, 47), gb(v, 23, 8) as u16)),
                3 => Some(Sys::GprmMode(gb(v, 19, 4) as u8, reg_or_data(v, imm, 47), gb(v, 23, 1) == 1)),
                4 => Some(Sys::Amx(reg_or_data(v, imm, 31))),
                6 => Some(Sys::HlButton(reg_or_data(v, imm, 31))),
                _ => None,
            };
            if gb(v, 51, 4) != 0 {
                c.link = link_ins(v);
            }
        }
        3 => {
            let imm = gb(v, 60, 1) == 1;
            c.cond = cond(op, Operand::Reg(gb(v, 47, 8) as u8), reg_or_data(v, gb(v, 55, 1) == 1, 15));
            let sop = gb(v, 59, 4) as u8;
            if sop != 0 {
                let src = if sop == 2 && !imm { Operand::Reg(gb(v, 19, 4) as u8) } else { reg_or_data(v, imm, 31) };
                c.set = Some((sop, gb(v, 35, 4) as u8, src));
            }
            if gb(v, 51, 4) != 0 {
                c.link = link_ins(v);
            }
        }
        4 => {
            let imm = gb(v, 60, 1) == 1;
            let sop = gb(v, 59, 4) as u8;
            if sop != 0 {
                c.set = Some((sop, gb(v, 51, 4) as u8, reg_or_data(v, imm, 47)));
            }
            c.cond = cond(op, Operand::Reg(gb(v, 51, 4) as u8), reg_or_data(v, gb(v, 55, 1) == 1, 31));
            c.link = link_sub(v);
            c.order = Order::SetThenCond;
        }
        5 | 6 => {
            let imm = gb(v, 60, 1) == 1;
            c.cond = if imm {
                cond(op, Operand::Reg(gb(v, 31, 8) as u8), Operand::Reg(gb(v, 23, 8) as u8))
            } else {
                cond(op, Operand::Reg(gb(v, 39, 8) as u8), reg_or_data(v, gb(v, 55, 1) == 1, 31))
            };
            let sop = gb(v, 59, 4) as u8;
            if sop != 0 {
                let src = if imm { Operand::Imm(gb(v, 47, 16) as u16) } else { Operand::Reg(gb(v, 47, 8) as u8) };
                c.set = Some((sop, gb(v, 51, 4) as u8, src));
            }
            c.link = link_sub(v);
            if gb(v, 63, 3) == 6 {
                c.order = Order::CondSetAlwaysLink;
            }
        }
        _ => c.valid = false,
    }
    c
}

const CMP: [&str; 8] = ["", "&", "==", "!=", ">=", ">", "<=", "<"];
const SET: [&str; 12] = ["", "=", "<->", "+=", "-=", "*=", "/=", "%=", "= rnd", "&=", "|=", "^="];

impl fmt::Display for Cmd {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if !self.valid {
            return write!(f, "(invalid {})", hex(&self.raw));
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(s) = &self.sys {
            parts.push(match s {
                Sys::Stn(a) => {
                    let names = ["audio", "subpicture", "angle"];
                    let v: Vec<String> = a.iter().zip(names).filter_map(|(o, n)| o.map(|o| format!("{n} = {o}"))).collect();
                    format!("SetSTN {}", v.join(", "))
                }
                Sys::NvTimer(t, p) => format!("SetNVTMR {t} s, PGC {p}"),
                Sys::GprmMode(g, v, counter) => format!("g{g} = {v}{}", if *counter { " (counter)" } else { "" }),
                Sys::Amx(v) => format!("SetAMXMD {v}"),
                Sys::HlButton(Operand::Imm(v)) => format!("SetHL_BTNN {}", v >> 10),
                Sys::HlButton(v) => format!("SetHL_BTNN {v}"),
            });
        }
        if let Some((op, g, src)) = &self.set {
            parts.push(format!("g{g} {} {src}", SET.get(*op as usize).unwrap_or(&"?")));
        }
        match &self.special {
            Some(Special::Goto(l)) => parts.push(format!("Goto {l}")),
            Some(Special::Break) => parts.push("Break".into()),
            Some(Special::SetTmpPml(lv, l)) => parts.push(format!("SetTmpPML {lv}, Goto {l}")),
            _ => {}
        }
        if let Some(l) = &self.link {
            parts.push(l.to_string());
        }
        if parts.is_empty() {
            parts.push("NOP".into());
        }
        if let Some((op, a, b)) = &self.cond {
            write!(f, "if ({a} {} {b}) ", CMP[*op as usize & 7])?;
        }
        write!(f, "{}", parts.join("; "))
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ")
}

/// The registers. SPRMs start as a region 1 player with English preferred, a 16:9 screen.
#[derive(Debug, Clone)]
pub struct Regs {
    pub gprm: [u16; 16],
    pub sprm: [u16; 24],
    /// Draws of `rnd` so far: each gives the next value in turn (1, 2, ... of its range), so a disc that picks
    /// a random transition until it finds one not yet played gets there, and a run is repeatable.
    pub draws: u32,
}

/// Registers compare by their contents; the `rnd` counter is not state of the disc.
impl PartialEq for Regs {
    fn eq(&self, o: &Regs) -> bool {
        self.gprm == o.gprm && self.sprm == o.sprm
    }
}

impl Eq for Regs {}

impl std::hash::Hash for Regs {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.gprm.hash(h);
        self.sprm.hash(h);
    }
}

impl Default for Regs {
    fn default() -> Regs {
        let mut sprm = [0u16; 24];
        sprm[0] = u16::from_be_bytes(*b"en");
        sprm[1] = 15;
        sprm[2] = 62;
        sprm[3] = 1;
        sprm[4] = 1;
        sprm[5] = 1;
        sprm[7] = 1;
        sprm[8] = 1 << 10;
        sprm[12] = u16::from_be_bytes(*b"US");
        sprm[13] = 15;
        sprm[14] = 3 << 10; // 16:9, normal
        sprm[15] = 0x5000;
        sprm[16] = u16::from_be_bytes(*b"en");
        sprm[18] = u16::from_be_bytes(*b"en");
        sprm[20] = 1;
        Regs { gprm: [0; 16], sprm, draws: 0 }
    }
}

impl Regs {
    fn get(&self, o: Operand) -> u16 {
        match o {
            Operand::Imm(v) => v,
            Operand::Reg(r) if r & 0x80 != 0 => self.sprm.get((r & 0x1f) as usize).copied().unwrap_or(0),
            Operand::Reg(r) => self.gprm[(r & 0x0f) as usize],
        }
    }

    fn set_op(&mut self, op: u8, g: u8, src: Operand) {
        let g = (g & 15) as usize;
        let d = self.get(src) as u32;
        let cur = self.gprm[g] as u32;
        self.gprm[g] = match op {
            1 => d,
            2 => {
                if let Operand::Reg(r) = src {
                    self.gprm[(r & 15) as usize] = cur as u16;
                }
                d
            }
            3 => (cur + d).min(0xffff),
            4 => cur.saturating_sub(d),
            5 => (cur * d).min(0xffff),
            6 => cur.checked_div(d).unwrap_or(0xffff),
            7 => cur.checked_rem(d).unwrap_or(0xffff),
            8 => {
                self.draws += 1;
                if d == 0 { 1 } else { (self.draws - 1) % d + 1 }
            }
            9 => cur & d,
            10 => cur | d,
            11 => cur ^ d,
            _ => cur,
        } as u16;
    }

    fn compare(&self, c: &Option<(u8, Operand, Operand)>) -> bool {
        let Some((op, a, b)) = c else { return true };
        let (a, b) = (self.get(*a), self.get(*b));
        match op {
            1 => a & b != 0,
            2 => a == b,
            3 => a != b,
            4 => a >= b,
            5 => a > b,
            6 => a <= b,
            7 => a < b,
            _ => false,
        }
    }
}

/// What running one command did.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Next,
    Goto(u8),
    Break,
    Link(Link),
}

/// Run one command on the registers.
pub fn exec(c: &Cmd, r: &mut Regs) -> Step {
    if !c.valid {
        return Step::Next;
    }
    let ok = match c.order {
        Order::SetThenCond => {
            if let Some((op, g, src)) = c.set {
                r.set_op(op, g, src);
            }
            r.compare(&c.cond)
        }
        _ => {
            let ok = r.compare(&c.cond);
            if ok {
                if let Some((op, g, src)) = c.set {
                    r.set_op(op, g, src);
                }
                if let Some(s) = &c.sys {
                    match *s {
                        Sys::Stn(a) => {
                            for (i, o) in a.iter().enumerate() {
                                if let Some(o) = o {
                                    r.sprm[i + 1] = r.get(*o);
                                }
                            }
                        }
                        Sys::NvTimer(t, p) => {
                            r.sprm[9] = r.get(t);
                            r.sprm[10] = p;
                        }
                        Sys::GprmMode(g, v, _) => r.gprm[(g & 15) as usize] = r.get(v),
                        Sys::Amx(v) => r.sprm[11] = r.get(v),
                        Sys::HlButton(v) => r.sprm[8] = r.get(v),
                    }
                }
                if let Some(Special::SetTmpPml(lv, _)) = c.special {
                    r.sprm[13] = lv as u16;
                }
            }
            ok
        }
    };
    let link_ok = ok || c.order == Order::CondSetAlwaysLink;
    match (&c.special, &c.link) {
        (Some(Special::Goto(l)), _) | (Some(Special::SetTmpPml(_, l)), _) if ok => Step::Goto(*l),
        (Some(Special::Break), _) if ok => Step::Break,
        (_, Some(l)) if link_ok => Step::Link(*l),
        _ => Step::Next,
    }
}

/// Run a command list (pre, post or a single button/cell command) until it links, breaks or ends.
pub fn run(cmds: &[[u8; 8]], r: &mut Regs) -> Option<Link> {
    let mut i = 0usize;
    let mut steps = 0;
    while i < cmds.len() && steps < 10_000 {
        steps += 1;
        match exec(&decode(&cmds[i]), r) {
            Step::Link(l) => return Some(l),
            Step::Break => return None,
            Step::Goto(l) => i = (l as usize).saturating_sub(1),
            Step::Next => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(h: &str) -> Cmd {
        let b: Vec<u8> = h.split_whitespace().map(|x| u8::from_str_radix(x, 16).unwrap()).collect();
        decode(&b.try_into().unwrap())
    }

    #[test]
    fn decodes_the_common_commands() {
        assert_eq!(d("30 02 00 00 00 03 00 00").to_string(), "JumpTT 3");
        assert_eq!(d("30 03 00 00 00 05 00 00").to_string(), "JumpVTS_TT 5");
        assert_eq!(d("30 05 00 04 00 02 00 00").to_string(), "JumpVTS_PTT 2 chapter 4");
        assert_eq!(d("30 06 00 00 00 42 00 00").to_string(), "JumpSS VMGM title menu");
        assert_eq!(d("30 06 00 01 01 83 00 00").to_string(), "JumpSS VTSM vts 1 title 1 root menu");
        assert_eq!(d("30 08 00 00 00 87 00 00").to_string(), "CallSS VTSM chapter menu");
        assert_eq!(d("20 04 00 00 00 00 00 07").to_string(), "LinkPGCN 7");
        assert_eq!(d("20 07 00 00 00 00 04 02").to_string(), "LinkCN 2 (button 1)");
        assert_eq!(d("20 01 00 00 00 00 00 10").to_string(), "RSM");
        assert_eq!(d("71 00 00 03 00 05 00 00").to_string(), "g3 = 5");
        assert_eq!(d("00 a1 00 03 00 02 00 09").to_string(), "if (g3 == 2) Goto 9");
        assert_eq!(d("56 01 00 00 0c 00 0c 01").to_string(), "SetHL_BTNN 3; LinkTopCell (button 3)");
        assert_eq!(d("00 02 00 00 00 00 00 00").to_string(), "Break");
    }

    #[test]
    fn runs_a_dispatcher() {
        // g3 = 2; if (g3 == g4) JumpTT 6 (a type-1 jump compares two registers, bytes 6 and 7)
        let prog: Vec<[u8; 8]> = vec![[0x71, 0, 0, 3, 0, 2, 0, 0], [0x30, 0x22, 0, 0, 0, 6, 0x03, 0x04]];
        assert_eq!(decode(&prog[1]).to_string(), "if (g3 == g4) JumpTT 6");
        let mut r = Regs::default();
        r.gprm[4] = 2;
        assert_eq!(run(&prog, &mut r), Some(Link::JumpTT(6)));
        assert_eq!(r.gprm[3], 2);
        r.gprm[4] = 1;
        assert_eq!(run(&prog, &mut r), None);
    }

    #[test]
    fn set_then_compare_link() {
        // type 4: g1 = 3 (imm), then if (g1 == 3) LinkTopCell button 2
        let c = d("91 a1 00 03 00 03 08 01");
        let mut r = Regs::default();
        assert_eq!(exec(&c, &mut r), Step::Link(Link::Sub(1, 2)));
        assert_eq!(r.gprm[1], 3);
    }
}
