//! `--selftest`: the harness's own arithmetic asserted — the noise, the `±`
//! formatting, the verdict wording. The bench target is a `harness = false` binary
//! that CI compiles but never runs, so its math has no `cargo test` to live in; this
//! flag is that test, run as `cargo bench --no-default-features -- --selftest`.
//! A failure prints what was got and what was wanted and exits non-zero; a panic's
//! backtrace helps nobody in the middle of a bench run.

use crate::measure::{Cell, noise};
use crate::report::{fmt_noise, fmt_time_noise, verdict};

/// A measured cell: the given median and noise, nothing failed, nothing absent.
fn measured(median_s: f64, noise_s: Option<f64>) -> Cell {
    Cell {
        median_s: Some(median_s),
        noise_s,
        peak_rss: None,
        hash: None,
        err: None,
        absent: false,
    }
}

/// A cell that never ran: the `--tool` rows (`absent`) and the failed ones (`err`).
fn empty(err: Option<String>, absent: bool) -> Cell {
    Cell {
        median_s: None,
        noise_s: None,
        peak_rss: None,
        hash: None,
        err,
        absent,
    }
}

/// One check: equal passes silently, unequal prints both sides and fails the run.
/// Every check runs — one failure does not hide the next.
fn eq<T, U>(name: &str, got: T, want: U) -> bool
where
    T: PartialEq<U> + std::fmt::Debug,
    U: std::fmt::Debug,
{
    if got == want {
        return true;
    }
    eprintln!("selftest FAIL: {name}: got {got:?}, want {want:?}");
    false
}

/// The cell a fixed sample set produces — median and noise computed the way `measure`
/// computes them — so a verdict is checked against samples, not against noise figures
/// made up to pass.
fn sampled(runs: &[f64]) -> Cell {
    let mut sorted = runs.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    measured(sorted[sorted.len() / 2], noise(runs))
}

pub(crate) fn selftest() -> std::process::ExitCode {
    let mut ok = true;
    // the noise of a cell: the runs' spread scaled to the median's standard error,
    // order-free, and nothing below two runs — one run says nothing about spread
    ok &= eq("noise of no runs", noise(&[]), None);
    ok &= eq("noise of one run", noise(&[1.0]), None);
    ok &= eq(
        "noise of identical runs",
        noise(&[1.0, 1.0, 1.0]),
        Some(0.0),
    );
    ok &= eq(
        "noise of 3, 1, 2",
        noise(&[3.0, 1.0, 2.0]),
        Some(1.4826 * 1.25 / 3.0_f64.sqrt()),
    );
    // the two shapes the verdict has to get right on fixed samples (#92): a single
    // 3x outlier on both sides does not hide a 10% shift at n=10…
    let mut base = [1.0; 10];
    base[9] = 3.0;
    let mut shifted = [1.1; 10];
    shifted[9] = 3.3;
    ok &= eq(
        "an outlier does not hide a 10% shift at n=10",
        verdict(&sampled(&base), &sampled(&shifted)),
        "+10% — slower",
    );
    // …and a 1% wobble at n=3 is not called a change
    ok &= eq(
        "a 1% wobble at n=3 is not a change",
        verdict(
            &sampled(&[1.000, 1.010, 0.990]),
            &sampled(&[1.010, 1.000, 1.020]),
        ),
        "+1% — within noise",
    );
    // the `±` figure keeps fmt_time's unit ladder, and below 1 ms keeps a decimal
    ok &= eq("fmt_noise below 1 ms", fmt_noise(0.0004), "0.4 ms");
    ok &= eq("fmt_noise at 4 ms", fmt_noise(0.004), "4 ms");
    ok &= eq("fmt_noise at 150 ms", fmt_noise(0.15), "150 ms");
    ok &= eq("fmt_noise at 2 s", fmt_noise(2.0), "2.0 s");
    ok &= eq("fmt_noise at 1 min", fmt_noise(63.4), "1 min 3 s");
    ok &= eq(
        "fmt_time_noise with a sub-ms error",
        fmt_time_noise(0.0463, Some(0.0004)),
        "46.3 ms ± 0.4 ms",
    );
    ok &= eq(
        "fmt_time_noise",
        fmt_time_noise(0.156, Some(0.004)),
        "156 ms ± 4 ms",
    );
    ok &= eq(
        "fmt_time_noise of a single run",
        fmt_time_noise(0.156, None),
        "156 ms",
    );
    ok &= eq(
        "fmt_time_noise",
        fmt_time_noise(5.29, Some(0.15)),
        "5.29 s ± 150 ms",
    );
    ok &= eq(
        "fmt_time_noise",
        fmt_time_noise(192.0, Some(3.2)),
        "3 min 12 s ± 3.2 s",
    );
    // the verdicts: within noise / faster / slower / unknown / absent / failed
    ok &= eq(
        "within noise",
        verdict(&measured(0.156, Some(0.004)), &measured(0.154, Some(0.005))),
        "-1% — within noise",
    );
    ok &= eq(
        "faster",
        verdict(&measured(0.20, Some(0.004)), &measured(0.17, Some(0.005))),
        "-15% — faster",
    );
    ok &= eq(
        "slower",
        verdict(&measured(0.156, Some(0.004)), &measured(0.180, Some(0.005))),
        "+15% — slower",
    );
    // the boundary itself: a gap exactly twice the errors added still counts as noise
    ok &= eq(
        "the boundary is noise",
        verdict(&measured(1.0, Some(0.25)), &measured(2.0, Some(0.25))),
        "+100% — within noise",
    );
    // a zero median has no percent; the gap itself prints, not NaN
    ok &= eq(
        "zero median",
        verdict(&measured(0.0, Some(0.001)), &measured(0.5, Some(0.001))),
        "+0.500 s — slower",
    );
    // one run on a side: a gap, but no noise to judge it against
    ok &= eq(
        "noise unknown",
        verdict(&measured(0.156, None), &measured(0.154, Some(0.005))),
        "-1% — noise unknown",
    );
    // cells that cannot be compared at all
    ok &= eq(
        "absent cell",
        verdict(&measured(0.156, Some(0.004)), &empty(None, true)),
        "—",
    );
    ok &= eq(
        "failed cell",
        verdict(
            &empty(Some("exit 1".into()), false),
            &measured(0.156, Some(0.004)),
        ),
        "n/a",
    );
    if ok {
        println!("selftest: the noise, the `±` formatting and the verdicts all asserted");
        std::process::ExitCode::SUCCESS
    } else {
        eprintln!("selftest failed");
        std::process::ExitCode::FAILURE
    }
}
