//! The built-in data as research/format-data publishes it (FORMAT.md, "Built-in data"): each
//! table the format depends on, rendered from the decoder's own copies into the bundle's text
//! formats (research/format-data/README.md). The test holds the bundle and FORMAT.md's SHA-256
//! lines to the code's tables, so they cannot drift apart; test builds only, nothing of this is
//! in the decoder.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

use crate::prelude::*;
use core::fmt::Write as _;
use std::path::PathBuf;

/// The bundle's directory.
fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../research/format-data")
}

/// A file of `rows`, after its comment lines.
fn file(comments: &[&str], rows: impl Iterator<Item = String>) -> String {
    let mut out = String::new();
    for c in comments {
        let _ = writeln!(out, "# {c}");
    }
    for row in rows {
        out.push_str(&row);
        out.push('\n');
    }
    out
}

fn join<T: alloc::string::ToString>(values: impl IntoIterator<Item = T>, sep: &str) -> String {
    values.into_iter().map(|v| v.to_string()).collect::<Vec<_>>().join(sep)
}

fn dictionary() -> String {
    let rows = (0..crate::dict::WORDS).map(|rank| {
        let word = crate::dict::word(rank).expect("every rank has a word");
        std::format!("{rank}\t{}", hex(&word))
    });
    file(&["The static dictionary (FORMAT.md, \"Static dictionary\"): rank, then the word's bytes in hex.", "columns: rank, bytes"], rows)
}

fn operation_priors() -> String {
    let rows = crate::priors::PRIORS.iter().enumerate().map(|(i, p)| std::format!("{i}\t{p}"));
    file(
        &["The operation model's priors (FORMAT.md, \"Inline layout\"): 12-bit probabilities of a 0 bit, 0 for no prior,", "in the order FORMAT.md gives the model's cells.", "columns: index, prior"],
        rows,
    )
}

fn literal_prior() -> String {
    let rows = (0..256).map(|before| {
        let row = crate::lit_prior::row(before);
        let counts = (0..256).map(|x| crate::lit_prior::below(row, x + 1).wrapping_sub(crate::lit_prior::below(row, x)));
        std::format!("{before}\t{}", join(counts, "\t"))
    });
    file(
        &["The literal prior (FORMAT.md, \"Inline layout\"): per byte, how often each byte followed it, out of 4096.", "columns: byte before, then 256 counts for bytes 0 to 255"],
        rows,
    )
}

#[allow(clippy::cast_possible_truncation)]
fn literal_prior_common() -> String {
    let rows = (0..256u16).map(|before| {
        let bits: String = (0..256u16).map(|b| if crate::lit_prior::common(before as u8, b as u8) { '1' } else { '0' }).collect();
        std::format!("{before}\t{bits}")
    });
    file(
        &["The literal prior's common pairs (FORMAT.md, \"Inline layout\"): 1 where some context of the prior gives", "the byte after the byte before at least 16/4096.", "columns: byte before, then 256 digits for bytes 0 to 255"],
        rows,
    )
}

fn fast_literal_contexts() -> String {
    let rows = crate::fast_tables::SETS.iter().enumerate().flat_map(|(set, t)| t.literal_context.iter().enumerate().map(move |(v, c)| std::format!("{set}\t{v}\t{c}")));
    file(
        &["The fast layout's literal contexts (FORMAT.md, \"Fast layout\"): per table set, the context of each", "literal-context value (byte before and class of the byte two before).", "columns: table set, value, context"],
        rows,
    )
}

fn fast_frequencies() -> String {
    let mut rows = Vec::new();
    for (set, t) in crate::fast_tables::SETS.iter().enumerate() {
        for (group, tables) in [("runs", t.runs), ("sources", t.sources), ("lengths", t.lengths), ("literals", t.literals)] {
            for (ctx, table) in tables.iter().enumerate() {
                for &(symbol, freq) in *table {
                    rows.push(std::format!("{set}\t{group}\t{ctx}\t{symbol}\t{freq}"));
                }
            }
        }
    }
    file(
        &[
            "The fast layout's static symbol frequencies (FORMAT.md, \"Fast layout\"): per table set, group and context, each",
            "symbol with a frequency, in the code's order; every context's frequencies and the escape's 1 sum to 1024.",
            "columns: table set, group, context, symbol, frequency",
        ],
        rows.into_iter(),
    )
}

fn fast_word_frequencies() -> String {
    let rows = crate::fast_words::WORDS.iter().enumerate().flat_map(|(set, ctxs)| {
        ctxs.iter().enumerate().flat_map(move |(ctx, forms)| forms.iter().enumerate().map(move |(form, f)| std::format!("{set}\t{ctx}\t{form}\t{f}")))
    });
    file(
        &["The fast layout's dictionary-word frequencies (FORMAT.md, \"Fast layout\"), out of 1024: per table set,", "literal context and word form.", "columns: table set, literal context, form, frequency"],
        rows,
    )
}

fn fast_word_ranks() -> String {
    let rows = crate::fast_words::RANKS.iter().map(|&(code, f)| std::format!("{code}\t{f}"));
    file(&["The fast layout's rank codes of dictionary words and their frequencies; with the escape's 1 they sum to 1024.", "columns: rank code, frequency"], rows)
}

fn small_tables() -> String {
    let mut rows = Vec::new();
    let mut put = |name: &str, values: Vec<i64>| {
        for (i, v) in values.into_iter().enumerate() {
            rows.push(std::format!("{name}\t{i}\t{v}"));
        }
    };
    let n = |v: &[u8]| v.iter().map(|&x| i64::from(x)).collect::<Vec<_>>();
    let u = |v: &[usize]| v.iter().map(|&x| i64::try_from(x).expect("small")).collect::<Vec<_>>();
    put("codec.BINARY_CLASS", n(&crate::codec::BINARY_CLASS));
    put("codec.EARLIER_CLASS", crate::codec::EARLIER_CLASS.iter().map(|&x| i64::from(x)).collect());
    put("codec.X86", n(&crate::codec::X86));
    put("codec.X86_FARTHER", n(&crate::codec::X86_FARTHER));
    put("soft.CLASS", n(&crate::soft::CLASS));
    put("soft.CLASS7", n(&crate::soft::CLASS7));
    put("model.MIX_CLASS", n(&crate::model::MIX_CLASS));
    put("fast2.CLASS", n(&crate::fast2::CLASS));
    put("fast2.CONTEXTS", u(&crate::fast2::CONTEXTS));
    put("fast2.ALPHABETS", u(&crate::fast2::ALPHABETS));
    put("fast.ALPHABETS", u(&crate::fast::ALPHABETS));
    put("fast.ESCAPE_BITS", crate::fast::ESCAPE_BITS.iter().map(|&x| i64::from(x)).collect());
    put("fast.CONTEXTS", u(&crate::fast::CONTEXTS));
    put("fast.FIELD_ALPHABETS", u(&crate::fast::FIELD_ALPHABETS));
    put("fast.FIELD_CONTEXTS", u(&crate::fast::FIELD_CONTEXTS));
    put("fast.FIELD_OFFSETS", u(&crate::fast::FIELD_OFFSETS));
    put("approx.FIELD_LEAD", crate::approx::FIELD_LEAD.iter().map(|&x| i64::from(x)).collect());
    put("cm.SQUASH_POINTS", crate::cm::SQUASH_POINTS.iter().map(|&x| i64::from(x)).collect());
    put("cm.APM_START", crate::cm::APM_START.iter().map(|&x| i64::from(x)).collect());
    put("words.CODE_ORDER", n(&crate::words::CODE_ORDER));
    put("fast_approx.FRACTION", crate::fast_approx::FRACTION.iter().map(|&x| i64::from(x)).collect());
    put("filter.RIP_OPS", n(&crate::filter::RIP_OPS));
    put("filter.RIP_OPS_0F", n(&crate::filter::RIP_OPS_0F));
    file(
        &["The smaller tables (FORMAT.md, \"Built-in data\"), each named by its module and constant in the source:", "every entry of each, in index order (booleans as 0 and 1).", "columns: table, index, value"],
        rows.into_iter(),
    )
}

fn dex_opcodes() -> String {
    let names = ["strings", "types", "protos", "fields", "methods"];
    let sizes = crate::dex::sizes();
    let rows = (0..=255u8).map(|op| {
        let (table, bits) = crate::dex::operand(op).map_or(("-", "-"), |(t, wide)| (names[t], if wide { "32" } else { "16" }));
        std::format!("{op}\t{}\t{table}\t{bits}", sizes[usize::from(op)])
    });
    file(
        &[
            "Filter 10's DEX instructions (FORMAT.md, \"Filter 3's rewriting\"): per opcode its code units (payloads apart:",
            "opcode 0 with a high byte 1, 2 or 3), the ID table its index operand at code unit 1 refers to (- for none), and",
            "that operand's width in bits.",
            "columns: opcode, units, table, bits",
        ],
        rows,
    )
}

/// Every file of the bundle and its content as the code's tables give it.
pub(crate) fn bundle() -> Vec<(&'static str, String)> {
    std::vec![
        ("dictionary.tsv", dictionary()),
        ("operation-priors.tsv", operation_priors()),
        ("literal-prior.tsv", literal_prior()),
        ("literal-prior-common.tsv", literal_prior_common()),
        ("fast-literal-contexts.tsv", fast_literal_contexts()),
        ("fast-frequencies.tsv", fast_frequencies()),
        ("fast-word-frequencies.tsv", fast_word_frequencies()),
        ("fast-word-ranks.tsv", fast_word_ranks()),
        ("small-tables.tsv", small_tables()),
        ("dex-opcodes.tsv", dex_opcodes()),
    ]
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// The bundle's files are the code's tables, byte for byte, and FORMAT.md's table of their SHA-256
/// lists each of them (and nothing else under research/format-data).
#[test]
fn format_data_is_the_codes_tables() {
    if PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml.orig").exists() {
        return;
    }
    let format = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../research/FORMAT.md")).expect("FORMAT.md");
    let mut wrong = Vec::new();
    let files = bundle();
    for (name, content) in &files {
        match std::fs::read(dir().join(name)) {
            Ok(stored) if stored == content.as_bytes() => {}
            Ok(_) => wrong.push(std::format!("{name}: differs from the code's tables")),
            Err(e) => wrong.push(std::format!("{name}: {e}")),
        }
        let line = std::format!("| `research/format-data/{name}` | `{}` |", hex(&ndelta_sha256::sha256(content.as_bytes())));
        if !format.contains(&line) {
            wrong.push(std::format!("FORMAT.md lacks: {line}"));
        }
    }
    let listed = format.matches("| `research/format-data/").count();
    if listed != files.len() {
        wrong.push(std::format!("FORMAT.md lists {listed} bundle files, the bundle has {}", files.len()));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Writes the bundle (run once by hand with --ignored when a table is added; the tables
/// themselves never change, and the test above then holds the files to them).
#[test]
#[ignore = "writes the bundle: run by hand when a table is added"]
#[allow(clippy::print_stdout)]
fn write_format_data() {
    std::fs::create_dir_all(dir()).expect("directory");
    for (name, content) in bundle() {
        std::fs::write(dir().join(name), &content).expect("write");
        std::println!("| `research/format-data/{name}` | `{}` |", hex(&ndelta_sha256::sha256(content.as_bytes())));
    }
}
