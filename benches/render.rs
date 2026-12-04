//! Hot paths behind a keypress: highlighting, tab expansion, patch selection and
//! a full frame. Inputs are synthetic and deterministic so runs compare across
//! machines and commits (`cargo bench -- --save-baseline before`, then
//! `--baseline before` after a change).
//!
//! `highlighted_diff/rs` is a ladder: the intercept is the per-call cost (query
//! compilation) and the slope the per-line cost; never read one point as either.

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use ratatui::{Terminal, backend::TestBackend};
use std::{hint::black_box, process::Command, time::Duration};
use ti::{
    app::App,
    diff::{expand_tabs, smallest_unified_diff},
    render::{draw, highlighted_diff, highlighted_file},
};

/// A Rust-looking file of `lines` lines; every tenth line is tab-indented so tab
/// expansion has work to do.
fn source(lines: usize) -> String {
    (0..lines)
        .map(|index| match index % 10 {
            0 => format!("\tfn item_{index}(value: u32) -> Option<&'static str> {{"),
            1..=8 => {
                format!("    let field_{index} = value.checked_add({index})?; // note {index}")
            }
            _ => "}".to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `source` with every seventh line edited (the first included, so a one-line
/// file still yields a patch): the shape of a real review patch.
fn edited(lines: usize) -> String {
    source(lines)
        .lines()
        .enumerate()
        .map(|(index, line)| {
            if index % 7 == 0 {
                line.replace("value", "input")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn unified(lines: usize) -> String {
    smallest_unified_diff(
        &source(lines),
        &edited(lines),
        "a/src/lib.rs",
        "b/src/lib.rs",
        3,
        Duration::from_secs(10),
    )
    .expect("synthetic sources always diff within budget")
    .patch
}

fn highlighting(c: &mut Criterion) {
    let mut group = c.benchmark_group("highlighted_diff/rs");
    for lines in [1, 10, 100, 1_000] {
        let diff = unified(lines);
        group.throughput(Throughput::Elements(diff.lines().count() as u64));
        group.bench_with_input(BenchmarkId::from_parameter(lines), &diff, |b, diff| {
            b.iter(|| highlighted_diff(black_box(diff), Some("rs")))
        });
    }
    group.finish();

    let diff = unified(1_000);
    c.bench_function("highlighted_diff/plain/1000", |b| {
        b.iter(|| highlighted_diff(black_box(&diff), None))
    });
    let file = edited(1_000);
    c.bench_function("highlighted_file/rs/1000", |b| {
        b.iter(|| highlighted_file(black_box(&file), Some("rs")))
    });
}

fn text(c: &mut Criterion) {
    let file = source(10_000);
    c.bench_function("expand_tabs/10000", |b| {
        b.iter(|| expand_tabs(black_box(&file)))
    });
    let (old, new) = (source(1_000), edited(1_000));
    c.bench_function("smallest_unified_diff/1000", |b| {
        b.iter(|| {
            smallest_unified_diff(
                black_box(&old),
                black_box(&new),
                "a",
                "b",
                3,
                Duration::from_secs(10),
            )
        })
    });
}

/// One full frame at a large terminal size, against a fixture repository with a
/// staged file and an unstaged edit, as the redraw loop sees it.
fn frame(c: &mut Criterion) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(path)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    };
    // No commit: a signed-commit setup (yubikey, pinentry) would block the bench.
    git(&["init", "-q"]);
    std::fs::create_dir_all(path.join("src")).unwrap();
    std::fs::write(path.join("src/lib.rs"), source(1_000)).unwrap();
    git(&["add", "src/lib.rs"]);
    std::fs::write(path.join("src/lib.rs"), edited(1_000)).unwrap();
    for directory in ["docs", "examples", "scripts"] {
        std::fs::create_dir_all(path.join(directory)).unwrap();
        std::fs::write(path.join(directory).join("note.md"), "# untracked\n").unwrap();
    }
    // Startup: `git status` plus one `git ls-files` per untracked directory, then
    // the first frame. Warm-cache only; a cold cache is dominated by the stat walk.
    c.bench_function("open/fixture", |b| {
        b.iter(|| App::open(Some(black_box(path.to_path_buf()))).unwrap())
    });
    let mut app = App::open(Some(path.to_path_buf())).unwrap();
    app.select_next().unwrap();
    app.force_preview().unwrap();
    let mut terminal = Terminal::new(TestBackend::new(200, 60)).unwrap();
    c.bench_function("draw/200x60", |b| {
        b.iter(|| {
            terminal
                .draw(|frame| draw(frame, black_box(&mut app)))
                .unwrap();
        })
    });
}

criterion_group!(benches, highlighting, text, frame);
criterion_main!(benches);
