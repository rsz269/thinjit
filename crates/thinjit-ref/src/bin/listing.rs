//! Shows a random function's IR, each instruction followed by the machine code
//! compiled from it, using what `CompiledFunction` says about its code
//! (`srclocs`, `relocs`, `data_ranges`, `landing_pads`), as a front end's
//! listing would. Addresses are offsets from the function's start.
//!
//! `cargo run -p thinjit-ref --bin listing [--color|--no-color] [SEED [BLOCKS [INSTS_PER_BLOCK]]]`
//!
//! Colours are on when the output is a terminal and `NO_COLOR` is not set.

use iced_x86::{
    Decoder, DecoderOptions, Formatter, FormatterOutput, FormatterTextKind, Instruction,
    IntelFormatter,
};
use std::io::IsTerminal;
use thinjit::ir::Inst;
use thinjit::{Function, Module, SourceLoc};
use thinjit_ref::generate::{Rng, Shape, generate, helper, helper_signature, signature};

/// ANSI colours, or none.
struct Style {
    on: bool,
}

impl Style {
    fn paint(&self, code: &str, text: &str) -> String {
        if self.on {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn ir(&self, t: &str) -> String {
        self.paint("1;34", t) // bold blue
    }
    fn offset(&self, t: &str) -> String {
        self.paint("2", t) // dim
    }
    fn note(&self, t: &str) -> String {
        self.paint("32", t) // green
    }
    fn data(&self, t: &str) -> String {
        self.paint("35", t) // magenta
    }
}

/// Formatter output with each kind of token in its colour.
struct Painted<'a> {
    text: String,
    style: &'a Style,
}

impl FormatterOutput for Painted<'_> {
    fn write(&mut self, text: &str, kind: FormatterTextKind) {
        let code = match kind {
            FormatterTextKind::Mnemonic | FormatterTextKind::Prefix => "1;33", // bold yellow
            FormatterTextKind::Register => "36",                               // cyan
            FormatterTextKind::Number => "35",                                 // magenta
            FormatterTextKind::LabelAddress | FormatterTextKind::FunctionAddress => "32", // green
            FormatterTextKind::Keyword => "2",                                 // dim: qword ptr
            _ => "",
        };
        if self.style.on && !code.is_empty() {
            self.text.push_str(&self.style.paint(code, text));
        } else {
            self.text.push_str(text);
        }
    }
}

/// `0x1f` or `-0x1f`.
fn signed_hex(v: i64) -> String {
    if v < 0 {
        format!("-{:#x}", v.unsigned_abs())
    } else {
        format!("{v:#x}")
    }
}

fn main() {
    let mut style = Style {
        on: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
    };
    let mut args: Vec<u64> = Vec::new();
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--color" => style.on = true,
            "--no-color" => style.on = false,
            _ => args.push(a.parse().expect("a number, --color or --no-color")),
        }
    }
    let arg = |n: usize, default: u64| args.get(n).copied().unwrap_or(default);
    let shape = Shape {
        blocks: arg(1, 3) as usize,
        insts_per_block: arg(2, 4) as usize,
    };

    let mut m = Module::new();
    let h = m.declare_extern("helper", helper_signature(), helper as *const u8);
    let id = m.declare_function("f", signature());
    let mut func = Function::default();
    generate(&mut Rng::new(arg(0, 1)), "f", shape, Some(h), &mut func);
    // Each instruction's source location is its own number.
    for n in 0..func.num_insts() {
        func.set_srcloc(Inst::from_index(n), SourceLoc::new(n as u32));
    }
    let compiled = m.define_function(id, &func).expect("valid IR").clone();
    m.finalize().unwrap();
    let base = m.get_function(id).unwrap();
    // SAFETY: the function's code is mapped readable and lives as long as `m`.
    let code = unsafe { std::slice::from_raw_parts(base, compiled.size()) };

    println!("{func}");
    let mut formatter = IntelFormatter::new();
    let o = formatter.options_mut();
    o.set_hex_prefix("0x");
    o.set_hex_suffix("");
    o.set_uppercase_hex(false);
    o.set_leading_zeros(false);
    o.set_branch_leading_zeros(false);
    o.set_space_after_operand_separator(true);
    o.set_space_between_memory_add_operators(true);
    o.set_space_between_memory_mul_operators(true);
    o.set_rip_relative_addresses(false);
    let mut out = Painted {
        text: String::new(),
        style: &style,
    };
    for span in compiled.srclocs() {
        let what = if span.loc.is_default() {
            "(prologue)".to_string()
        } else {
            func.inst_to_string(Inst::from_index(span.loc.bits() as usize))
        };
        println!("{}", style.ir(&format!("; {what}")));
        let mut at = span.start;
        while at < span.end {
            // Jump tables are data: shown as offsets from the table, not decoded.
            if let Some(&(_, end)) = compiled
                .data_ranges()
                .iter()
                .find(|d| d.0 == at && d.1 > d.0)
            {
                let table = at;
                for w in code[at as usize..end as usize].chunks(4) {
                    let rel = i32::from_le_bytes(w.try_into().unwrap()) as i64;
                    let target = format!("{:#x}", table as i64 + rel);
                    println!(
                        "    {}  {} {}  {}",
                        style.offset(&format!("{at:#06x}")),
                        style.data(".rel32"),
                        style.data(&signed_hex(rel)),
                        style.note(&format!("; -> {target}")),
                    );
                    at += 4;
                }
                continue;
            }
            let stop = compiled
                .data_ranges()
                .iter()
                .map(|d| d.0)
                .filter(|&d| d > at)
                .min()
                .unwrap_or(span.end)
                .min(span.end);
            let bytes = &code[at as usize..stop as usize];
            // Decoded at its offset, so branch targets read as offsets too.
            let mut decoder = Decoder::with_ip(64, bytes, at as u64, DecoderOptions::NONE);
            let mut i = Instruction::default();
            while decoder.can_decode() {
                let offset = at + (decoder.position() as u32);
                decoder.decode_out(&mut i);
                out.text.clear();
                formatter.format(&i, &mut out);
                let note = compiled
                    .relocs()
                    .iter()
                    .find(|r| r.offset >= offset && r.offset < offset + i.len() as u32)
                    .map(|r| format!("; {}", m.name(r.func)))
                    .or_else(|| {
                        compiled
                            .landing_pads()
                            .iter()
                            .find(|p| p.1 == offset)
                            .map(|_| "; landing pad".to_string())
                    });
                match note {
                    Some(n) => println!(
                        "    {}  {}  {}",
                        style.offset(&format!("{offset:#06x}")),
                        out.text,
                        style.note(&n)
                    ),
                    None => println!(
                        "    {}  {}",
                        style.offset(&format!("{offset:#06x}")),
                        out.text
                    ),
                }
            }
            at = stop;
        }
    }
}
