//! Blu-ray HDMV navigation: MovieObject.bdmv and the 12-byte navigation commands it and the IG buttons carry.
//! (owner: ops worker)
//!
//! Layout and command set as in libbluray (src/libbluray/hdmv/mobj_parse.c, hdmv_insn.h, hdmv_vm.c, mobj_print.c).
//! A command is: op count (3 bits), group (2), sub-group (3), immediate flags for operands 1 and 2, branch
//! option (4 bits), compare option (4), set option (5), then the destination and source operands (32 bits each).
//! A non-immediate operand names a register: bit 31 set = player status register (PSR) bits 0-6, else general
//! purpose register (GPR) bits 0-11.

use anyhow::bail;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cmd {
    pub op_cnt: u8,
    pub grp: u8,
    pub sub_grp: u8,
    pub imm1: bool,
    pub imm2: bool,
    pub branch_opt: u8,
    pub cmp_opt: u8,
    pub set_opt: u8,
    pub dst: u32,
    pub src: u32,
}

impl Cmd {
    pub fn parse(b: &[u8]) -> Cmd {
        Cmd {
            op_cnt: b[0] >> 5,
            grp: (b[0] >> 3) & 3,
            sub_grp: b[0] & 7,
            imm1: b[1] & 0x80 != 0,
            imm2: b[1] & 0x40 != 0,
            branch_opt: b[1] & 15,
            cmp_opt: b[2] & 15,
            set_opt: b[3] & 31,
            dst: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
            src: u32::from_be_bytes([b[8], b[9], b[10], b[11]]),
        }
    }

    /// What the command is, by kind.
    pub fn op(&self) -> Op {
        use Op::*;
        match (self.grp, self.sub_grp) {
            (0, 0) => match self.branch_opt {
                0 => Nop,
                1 => Goto,
                2 => Break,
                _ => Unknown,
            },
            (0, 1) => match self.branch_opt {
                0 => JumpObject,
                1 => JumpTitle,
                2 => CallObject,
                3 => CallTitle,
                4 => Resume,
                _ => Unknown,
            },
            (0, 2) => match self.branch_opt {
                0 => PlayPl,
                1 => PlayPlPi,
                2 => PlayPlMk,
                3 => TerminatePl,
                4 => LinkPi,
                5 => LinkMk,
                _ => Unknown,
            },
            (1, _) => Cmp(self.cmp_opt),
            (2, 0) => Set(self.set_opt),
            (2, 1) => match self.set_opt {
                1 => SetStream,
                2 => SetNvTimer,
                3 => SetButtonPage,
                4 => EnableButton,
                5 => DisableButton,
                6 => SetSecStream,
                7 => PopupOff,
                8 => StillOn,
                9 => StillOff,
                10 => SetOutputMode,
                11 => SetStreamSs,
                _ => SetSystem(self.set_opt),
            },
            _ => Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Nop,
    Goto,
    Break,
    JumpObject,
    JumpTitle,
    CallObject,
    CallTitle,
    Resume,
    PlayPl,
    PlayPlPi,
    PlayPlMk,
    TerminatePl,
    LinkPi,
    LinkMk,
    /// Compare option: 1 bc, 2 eq, 3 ne, 4 ge, 5 gt, 6 le, 7 lt.
    Cmp(u8),
    /// Set option: 1 move, 2 swap, 3 add, 4 sub, 5 mul, 6 div, 7 mod, 8 rnd, 9 and, 10 or, 11 xor, 12 bitset,
    /// 13 bitclr, 14 shl, 15 shr.
    Set(u8),
    SetStream,
    SetNvTimer,
    SetButtonPage,
    EnableButton,
    DisableButton,
    SetSecStream,
    PopupOff,
    StillOn,
    StillOff,
    SetOutputMode,
    SetStreamSs,
    SetSystem(u8),
    Unknown,
}

const CMP: [&str; 8] = ["?", "bc", "==", "!=", ">=", ">", "<=", "<"];
const SET: [&str; 16] = ["?", "=", "<->", "+=", "-=", "*=", "/=", "%=", "rnd", "&=", "|=", "^=", "bitset", "bitclr", "<<=", ">>="];

fn operand(v: u32, imm: bool) -> String {
    if imm {
        format!("{v}")
    } else if v & 0x8000_0000 != 0 {
        format!("PSR{}", v & 0x7f)
    } else {
        format!("GPR{}", v & 0xfff)
    }
}

impl fmt::Display for Cmd {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let a = operand(self.dst, self.imm1);
        let b = operand(self.src, self.imm2);
        let one = |name: &str| format!("{name} {a}");
        let s = match self.op() {
            Op::Nop => "Nop".into(),
            Op::Goto => one("Goto"),
            Op::Break => "Break".into(),
            Op::JumpObject => one("JumpObject"),
            Op::JumpTitle => one("JumpTitle"),
            Op::CallObject => one("CallObject"),
            Op::CallTitle => one("CallTitle"),
            Op::Resume => "Resume".into(),
            Op::PlayPl => one("PlayPL"),
            Op::PlayPlPi => format!("PlayPLatPI {a} {b}"),
            Op::PlayPlMk => format!("PlayPLatMK {a} {b}"),
            Op::TerminatePl => "TerminatePL".into(),
            Op::LinkPi => one("LinkPI"),
            Op::LinkMk => one("LinkMK"),
            Op::Cmp(c) => format!("if {a} {} {b}", CMP[c as usize & 7]),
            Op::Set(8) => format!("{a} = rnd({b})"),
            Op::Set(s) => format!("{a} {} {b}", SET.get(s as usize).unwrap_or(&"?")),
            Op::SetButtonPage => {
                let mut p = vec![];
                if self.dst & 0x8000_0000 != 0 {
                    p.push(format!("button {}", if self.imm1 { (self.dst & 0xffff).to_string() } else { a.clone() }));
                }
                if self.src & 0x8000_0000 != 0 {
                    p.push(format!("page {}", if self.imm2 { (self.src & 0xff).to_string() } else { b.clone() }));
                }
                format!("SetButtonPage {}", p.join(" "))
            }
            Op::EnableButton => format!("EnableButton {}", self.dst & 0xffff),
            Op::DisableButton => format!("DisableButton {}", self.dst & 0xffff),
            Op::SetStream => format!("SetStream {:#x} {:#x}", self.dst, self.src),
            Op::SetSecStream => format!("SetSecStream {:#x} {:#x}", self.dst, self.src),
            Op::SetStreamSs => format!("SetStreamSS {:#x} {:#x}", self.dst, self.src),
            Op::SetNvTimer => format!("SetNVTimer {a} {b}"),
            Op::PopupOff => "PopupOff".into(),
            Op::StillOn => "StillOn".into(),
            Op::StillOff => "StillOff".into(),
            Op::SetOutputMode => format!("SetOutputMode {a}"),
            Op::SetSystem(o) => format!("SetSystem({o}) {a} {b}"),
            Op::Unknown => format!("? {:02x}{:02x} {:#x} {:#x}", self.grp, self.sub_grp, self.dst, self.src),
        };
        f.write_str(&s)
    }
}

#[derive(Debug, Clone, Default)]
pub struct MovieObject {
    pub resume: bool,
    pub menu_call_mask: bool,
    pub title_search_mask: bool,
    pub cmds: Vec<Cmd>,
}

/// MovieObject.bdmv: "MOBJ", version, the objects from byte 40 (u32 length, u32 reserved, u16 count).
pub fn parse(d: &[u8]) -> anyhow::Result<Vec<MovieObject>> {
    if d.len() < 50 || &d[..4] != b"MOBJ" {
        bail!("not a MovieObject.bdmv (no MOBJ header)");
    }
    let n = u16::from_be_bytes([d[48], d[49]]) as usize;
    let mut p = 50;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        if d.len() < p + 4 {
            bail!("MovieObject.bdmv cut short");
        }
        let flags = d[p];
        let k = u16::from_be_bytes([d[p + 2], d[p + 3]]) as usize;
        p += 4;
        if d.len() < p + 12 * k {
            bail!("MovieObject.bdmv cut short");
        }
        out.push(MovieObject {
            resume: flags & 0x80 != 0,
            menu_call_mask: flags & 0x40 != 0,
            title_search_mask: flags & 0x20 != 0,
            cmds: (0..k).map(|i| Cmd::parse(&d[p + 12 * i..p + 12 * i + 12])).collect(),
        });
        p += 12 * k;
    }
    Ok(out)
}

// ---------------------------------------------------------------- registers

/// The registers a button or movie object reads: 4096 GPRs and 128 PSRs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Regs {
    pub gpr: Vec<u32>,
    pub psr: Vec<u32>,
    rnd: u32,
}

impl Default for Regs {
    fn default() -> Self {
        let mut psr = vec![0u32; 128];
        // Initial values as in libbluray's register.c: no stream selected yet, button 1, page 0, language codes.
        psr[1] = 0xff; // primary audio
        psr[2] = 0x0fff; // PG/text subtitle
        psr[10] = 0xffff; // selected button: none
        psr[15] = 0x1; // audio capability: LPCM 2ch
        psr[16] = u32::from_be_bytes([0, b'e', b'n', b'g']);
        psr[17] = u32::from_be_bytes([0, b'e', b'n', b'g']);
        psr[18] = u32::from_be_bytes([0, b'e', b'n', b'g']);
        psr[19] = u32::from_be_bytes([0, b'u', b's', 0]);
        psr[20] = 1; // region A
        psr[29] = 0x03; // video capability: secondary video, HD
        psr[31] = 0x0250; // profile 5, player version 2.5
        Regs { gpr: vec![0; 4096], psr, rnd: 0 }
    }
}

impl Regs {
    pub fn get(&self, v: u32, imm: bool) -> u32 {
        if imm {
            v
        } else if v & 0x8000_0000 != 0 {
            self.psr[(v & 0x7f) as usize]
        } else {
            self.gpr[(v & 0xfff) as usize]
        }
    }

    fn put(&mut self, v: u32, x: u32) {
        // Programs may only write GPRs (PSRs are set by system commands).
        if v & 0x8000_0000 == 0 {
            self.gpr[(v & 0xfff) as usize] = x;
        }
    }

    /// A compact identity of the GPRs that are set (for telling register states apart).
    pub fn key(&self) -> Vec<(u16, u32)> {
        self.gpr.iter().enumerate().filter(|(_, v)| **v != 0).map(|(i, v)| (i as u16, *v)).collect()
    }
}

/// What running one command did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Go on with the next command.
    Next,
    /// Skip the next command (a false comparison).
    Skip,
    /// Continue at this command index.
    Goto(usize),
    /// End the program (Break).
    Break,
    JumpObject(u32),
    CallObject(u32),
    JumpTitle(u32),
    CallTitle(u32),
    Resume,
    /// Play a playlist (from a play item or a mark).
    Play { playlist: u32, item: Option<u32>, mark: Option<u32> },
    /// Show a page (and/or select a button) of the current IG menu.
    ButtonPage { button: Option<u32>, page: Option<u32> },
    /// Something only a playing menu or playlist reacts to (streams, link, still, popup off): go on.
    Ignored,
}

/// Run one command on the registers.
pub fn exec(c: &Cmd, r: &mut Regs) -> Step {
    let a = r.get(c.dst, c.imm1);
    let b = r.get(c.src, c.imm2);
    match c.op() {
        Op::Nop => Step::Next,
        Op::Goto => Step::Goto(a as usize),
        Op::Break => Step::Break,
        Op::JumpObject => Step::JumpObject(a),
        Op::CallObject => Step::CallObject(a),
        Op::JumpTitle => Step::JumpTitle(a),
        Op::CallTitle => Step::CallTitle(a),
        Op::Resume => Step::Resume,
        Op::PlayPl => Step::Play { playlist: a, item: None, mark: None },
        Op::PlayPlPi => Step::Play { playlist: a, item: Some(b), mark: None },
        Op::PlayPlMk => Step::Play { playlist: a, item: None, mark: Some(b) },
        Op::Cmp(o) => {
            let t = match o {
                1 => a & b == b,
                2 => a == b,
                3 => a != b,
                4 => a >= b,
                5 => a > b,
                6 => a <= b,
                7 => a < b,
                _ => true,
            };
            if t { Step::Next } else { Step::Skip }
        }
        Op::Set(o) => {
            let v = match o {
                1 => b,
                2 => {
                    // swap: the source is a register too
                    r.put(c.src, a);
                    b
                }
                3 => a.wrapping_add(b),
                4 => a.saturating_sub(b),
                5 => a.wrapping_mul(b),
                6 => a.checked_div(b).unwrap_or(a),
                7 => a.checked_rem(b).unwrap_or(a),
                8 => {
                    // rnd: 1, 2, 3, ... in turn, within 1..=b
                    r.rnd += 1;
                    if b == 0 { 1 } else { (r.rnd - 1) % b + 1 }
                }
                9 => a & b,
                10 => a | b,
                11 => a ^ b,
                12 => a | (1u32.checked_shl(b).unwrap_or(0)),
                13 => a & !(1u32.checked_shl(b).unwrap_or(0)),
                14 => a.checked_shl(b).unwrap_or(0),
                15 => a.checked_shr(b).unwrap_or(0),
                _ => a,
            };
            r.put(c.dst, v);
            Step::Next
        }
        Op::SetButtonPage => {
            let button = (c.dst & 0x8000_0000 != 0).then_some(if c.imm1 { c.dst & 0xffff } else { a & 0xffff });
            let page = (c.src & 0x8000_0000 != 0).then_some(if c.imm2 { c.src & 0xff } else { b & 0xff });
            if let Some(bn) = button {
                r.psr[10] = bn;
            }
            if let Some(p) = page {
                r.psr[11] = p;
            }
            Step::ButtonPage { button, page }
        }
        Op::SetStream => {
            // primary audio (dst bit 31: number in bits 16-23) and PG (src bit 31: number in bits 0-11)
            if c.dst & 0x8000_0000 != 0 {
                r.psr[1] = (if c.imm1 { c.dst } else { a }) >> 16 & 0xff;
            }
            Step::Ignored
        }
        _ => Step::Ignored,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(hex: &str) -> Cmd {
        let b: Vec<u8> = (0..12).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap()).collect();
        Cmd::parse(&b)
    }

    #[test]
    fn decodes_commands() {
        // PlayPL 1 (immediate)
        let c = cmd("228000000000000100000000");
        assert_eq!(c.op(), Op::PlayPl);
        assert_eq!(c.to_string(), "PlayPL 1");
        // GPR1 = 5
        let c = cmd("504000010000000100000005");
        assert_eq!(c.op(), Op::Set(1));
        let mut r = Regs::default();
        assert_eq!(exec(&c, &mut r), Step::Next);
        assert_eq!(r.gpr[1], 5);
        // if GPR1 == 5
        let c = cmd("484002000000000100000005");
        assert_eq!(c.to_string(), "if GPR1 == 5");
        assert_eq!(exec(&c, &mut r), Step::Next);
        r.gpr[1] = 4;
        assert_eq!(exec(&c, &mut r), Step::Skip);
        // SetButtonPage button 3 page 2
        let c = cmd("51c000038000000380000002");
        assert_eq!(c.op(), Op::SetButtonPage);
        assert_eq!(exec(&c, &mut r), Step::ButtonPage { button: Some(3), page: Some(2) });
        assert_eq!((r.psr[10], r.psr[11]), (3, 2));
    }
}
