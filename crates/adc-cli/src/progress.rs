//! Per-stage progress display. Interactive: `stage` runs the future inside a
//! span that `IndicatifLayer` turns into a spinner. Non-interactive: prints
//! plain `[time] [ADC] › start/success  message` lines that never redraw,
//! so output stays readable when piped to a file or a CI log.
//!
//! `--verbose 0` silences both modes.

use std::future::Future;
use std::io::IsTerminal;
use std::sync::atomic::{AtomicU8, Ordering};

use indicatif::ProgressStyle;
use tracing::Instrument;
use tracing_indicatif::span_ext::IndicatifSpanExt;

/// Names of the spans that `IndicatifLayer` draws as spinner rows.
pub const STAGE_SPAN_NAME: &str = "adc_stage";
pub const INFO_SPAN_NAME: &str = "adc_info";

static VERBOSE: AtomicU8 = AtomicU8::new(1);

/// `{spinner} {msg}` with the finished frame recolored to `finish_glyph`
/// instead of indicatif's default blank space (which would leave the
/// finish message one column off from where the spinner had been ticking).
/// Colored per-frame via `tick_strings` since the template's `:.cyan`
/// modifier can't color the spinning and finished frames differently.
fn colored_spinner_style(finish_color: &str, finish_glyph: char) -> ProgressStyle {
    const SPIN_FRAMES: &str = "⠁⠁⠉⠙⠚⠒⠂⠂⠒⠲⠴⠤⠄⠄⠤⠠⠠⠤⠦⠖⠒⠐⠐⠒⠓⠋⠉⠈⠈";
    let mut frames: Vec<String> = SPIN_FRAMES
        .chars()
        .map(|c| format!("\u{1b}[36m{c}\u{1b}[0m"))
        .collect();
    frames.push(format!("{finish_color}{finish_glyph}\u{1b}[0m"));
    let frame_refs: Vec<&str> = frames.iter().map(String::as_str).collect();

    ProgressStyle::with_template("{spinner} {msg}")
        .expect("static template is valid")
        .tick_strings(&frame_refs)
}

/// `stage`'s style: green `✓` on finish.
pub fn spinner_style() -> ProgressStyle {
    colored_spinner_style("\u{1b}[32m", '\u{2713}')
}

/// `stage`'s style when the future resolved to `Err` — red `✗` instead of
/// the usual green `✓`, so a failed stage doesn't render as if it succeeded.
fn error_spinner_style() -> ProgressStyle {
    colored_spinner_style("\u{1b}[31m", '\u{2717}')
}

/// `info`'s style: blue `ℹ` on finish.
fn info_style() -> ProgressStyle {
    colored_spinner_style("\u{1b}[34m", '\u{2139}')
}

pub fn set_verbose(verbose: u8) {
    VERBOSE.store(verbose, Ordering::Relaxed);
}

pub fn verbose() -> u8 {
    VERBOSE.load(Ordering::Relaxed)
}

/// `--verbose 2` forces non-interactive even on a real tty: its per-request
/// debug spans render through `sync_slots`'s own `MultiProgress`, a
/// separate draw surface from `IndicatifLayer`'s — the two can't coordinate
/// redraws, so mixing them corrupts the screen.
pub fn interactive() -> bool {
    std::io::stderr().is_terminal() && VERBOSE.load(Ordering::Relaxed) < 2
}

pub async fn stage<F, T, E>(message: &str, fut: F) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    if VERBOSE.load(Ordering::Relaxed) == 0 {
        return fut.await;
    }

    if interactive() {
        let span = tracing::info_span!(STAGE_SPAN_NAME);
        span.pb_set_style(&spinner_style());
        span.pb_set_message(message);
        span.pb_set_finish_message(message);
        // `span` (not just its clone below) has to outlive the await: the
        // finish render only fires once every clone of the span is gone, so
        // restyling on `Err` has to happen while this one is still alive,
        // before it's dropped at the end of this block.
        let result = fut.instrument(span.clone()).await;
        if result.is_err() {
            span.pb_set_style(&error_spinner_style());
        }
        result
    } else {
        print_line('\u{25b6}', "start", message);
        let result = fut.await;
        match &result {
            Ok(_) => print_line('\u{2714}', "success", message),
            Err(_) => print_line('\u{2717}', "failed", message),
        }
        result
    }
}

/// Runs two independent stages at the same time but reports them one after
/// the other, so the output matches running `first` then `second`: the second
/// stage only starts its display once the first one has succeeded, and a
/// failed first stage drops the second without ever reporting it.
pub async fn stage_pair<A, B, E>(
    first_message: &str,
    first: impl Future<Output = Result<A, E>>,
    second_message: &str,
    second: impl Future<Output = Result<B, E>>,
) -> Result<(A, B), E> {
    let (opened, wait) = tokio::sync::oneshot::channel::<()>();
    let first = async {
        let value = stage(first_message, first).await?;
        let _ = opened.send(());
        Ok(value)
    };
    let second = async {
        tokio::pin!(second);
        // A dropped sender means the first stage failed, which ends the pair.
        let gate = async {
            if wait.await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(gate);
        let early = tokio::select! {
            out = &mut second => Some(out),
            () = &mut gate => None,
        };
        if early.is_some() {
            gate.await;
        }
        stage(second_message, async {
            match early {
                Some(out) => out,
                None => second.await,
            }
        })
        .await
    };
    tokio::try_join!(first, second)
}

pub fn finish_ok() {
    if VERBOSE.load(Ordering::Relaxed) > 0 && !interactive() {
        print_line('\u{2605}', "star", "All is well, see you next time!");
    }
}

/// A one-shot informational line — a fact being reported, not a
/// `stage`-style task with a start/finish lifecycle. Interactive mode still
/// goes through `IndicatifLayer` (span entered and immediately dropped, no
/// future to await) rather than a bare `eprintln!`, so it lines up visually
/// with the `stage` lines above it.
pub fn info(message: &str) {
    if VERBOSE.load(Ordering::Relaxed) == 0 {
        return;
    }

    if interactive() {
        let span = tracing::info_span!(INFO_SPAN_NAME);
        span.pb_set_style(&info_style());
        span.pb_set_message(message);
        span.pb_set_finish_message(message);
        let _entered = span.enter();
    } else {
        print_line('\u{2139}', "info", message);
    }
}

pub fn print_line(icon: char, label: &str, message: &str) {
    print_scoped_line("ADC", icon, label, message);
}

/// `print_line` with an explicit scope tag instead of `ADC` — backend-owned
/// lines (`http_debug`/`sync_debug`) use their backend's own
/// `BackendMetadata::log_scope` (`APISIX`) instead.
pub fn print_scoped_line(scope: &str, icon: char, label: &str, message: &str) {
    eprintln!("{}", format_scoped_line(scope, icon, label, message));
}

/// `print_scoped_line`, minus the printing — `sync_debug` buffers lines
/// (each keeping its own timestamp) and flushes a whole event's block in
/// one write instead of interleaving with concurrent events.
pub fn format_scoped_line(scope: &str, icon: char, label: &str, message: &str) -> String {
    let is_terminal = std::io::stderr().is_terminal();
    let now = jiff::ZonedDateTime::now().strftime("%I:%M:%S %p");
    let meta = format!("[{now}] [{scope}] \u{203a}");
    let meta = if is_terminal {
        format!("\u{1b}[90m{meta}\u{1b}[0m")
    } else {
        meta
    };
    format!(
        "{meta} {}{message}",
        colored_icon_and_label(icon, label, is_terminal)
    )
}

/// `start`/`success` green, `error`/`debug` red, `star` yellow, everything
/// else (`info`, `progress`) blue.
fn colored_icon_and_label(icon: char, label: &str, is_terminal: bool) -> String {
    let padded = format!("{label:<10}");
    if !is_terminal {
        return format!("{icon}  {padded}");
    }
    let color = match label {
        "start" | "success" => "\u{1b}[32m",
        "error" | "debug" => "\u{1b}[31m",
        "star" => "\u{1b}[33m",
        _ => "\u{1b}[34m",
    };
    let trimmed_len = label.len();
    let pad = &padded[trimmed_len..];
    format!("{color}{icon}\u{1b}[0m  {color}\u{1b}[4m{label}\u{1b}[0m{pad}")
}

/// `12s` / `3m05s` / `1h02m`.
pub fn compact_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// `(percent, eta)` for a `completed`/`total` sync in progress, given how
/// long `elapsed` has taken so far — shared by `sync_slots` and
/// `sync_report`'s progress rendering, which otherwise duplicated this same
/// arithmetic. `0` completed reports a `0` ETA rather than dividing by it;
/// `total == 0` reports `100%` rather than dividing by that instead.
/// `completed * 100` is done in `u128` so it can't overflow before the
/// divide, and the result is clamped to `100` in case `completed` ever ends
/// up above `total`.
pub fn percent_and_eta(
    completed: u64,
    total: u64,
    elapsed: std::time::Duration,
) -> (u64, std::time::Duration) {
    let percent = if total == 0 {
        100
    } else {
        ((u128::from(completed) * 100) / u128::from(total)).min(100) as u64
    };
    let eta = if completed > 0 {
        let secs_per_event = elapsed.as_secs_f64() / completed as f64;
        std::time::Duration::from_secs_f64(secs_per_event * total.saturating_sub(completed) as f64)
    } else {
        std::time::Duration::ZERO
    };
    (percent, eta)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use super::*;

    async fn within<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .expect("stages ran one after the other")
    }

    #[tokio::test]
    async fn both_stages_run_at_the_same_time() {
        let (signal, wait) = tokio::sync::oneshot::channel();
        let first = async {
            wait.await.unwrap();
            Ok::<_, &str>(1)
        };
        let second = async {
            signal.send(()).unwrap();
            Ok::<_, &str>(2)
        };

        let result = within(stage_pair("first", first, "second", second)).await;

        assert_eq!(result, Ok((1, 2)));
    }

    #[tokio::test]
    async fn a_failed_first_stage_cancels_the_second() {
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = Dropped(dropped.clone());
        let first = async { Err::<u8, _>("first failed") };
        let second = async move {
            let _guard = guard;
            std::future::pending::<Result<u8, &str>>().await
        };

        let result = within(stage_pair("first", first, "second", second)).await;

        assert_eq!(result, Err("first failed"));
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_failed_second_stage_is_returned_after_the_first_succeeds() {
        let first = async { Ok::<_, &str>(1) };
        let second = async { Err::<u8, _>("second failed") };

        let result = within(stage_pair("first", first, "second", second)).await;

        assert_eq!(result, Err("second failed"));
    }

    #[test]
    fn percent_and_eta_does_not_overflow_when_completed_times_100_exceeds_u64() {
        let completed = 200_000_000_000_000_000;
        let total = 400_000_000_000_000_000;
        let (percent, _eta) = percent_and_eta(completed, total, std::time::Duration::ZERO);
        assert_eq!(percent, 50);
    }

    #[test]
    fn percent_and_eta_clamps_to_100_when_completed_exceeds_total() {
        let (percent, _eta) = percent_and_eta(150, 100, std::time::Duration::ZERO);
        assert_eq!(percent, 100);
    }

    #[test]
    fn spinner_style_ends_on_a_green_checkmark() {
        let final_frame = spinner_style().get_final_tick_str().to_string();
        assert!(
            final_frame.contains('\u{2713}'),
            "{final_frame:?} should contain a checkmark"
        );
        assert!(
            final_frame.contains("\u{1b}[32m"),
            "{final_frame:?} should be green"
        );
    }

    #[test]
    fn compact_duration_formats_seconds() {
        assert_eq!(compact_duration(std::time::Duration::from_secs(0)), "0s");
        assert_eq!(compact_duration(std::time::Duration::from_secs(12)), "12s");
        assert_eq!(compact_duration(std::time::Duration::from_secs(59)), "59s");
    }

    #[test]
    fn compact_duration_formats_minutes_with_zero_padded_seconds() {
        assert_eq!(compact_duration(std::time::Duration::from_secs(60)), "1m00s");
        assert_eq!(
            compact_duration(std::time::Duration::from_secs(185)),
            "3m05s"
        );
        assert_eq!(
            compact_duration(std::time::Duration::from_secs(3599)),
            "59m59s"
        );
    }

    #[test]
    fn compact_duration_formats_hours_with_zero_padded_minutes() {
        assert_eq!(compact_duration(std::time::Duration::from_secs(3600)), "1h00m");
        assert_eq!(
            compact_duration(std::time::Duration::from_secs(3600 * 3 + 60 * 2 + 5)),
            "3h02m"
        );
    }

    #[test]
    fn error_spinner_style_ends_on_a_red_x() {
        let final_frame = error_spinner_style().get_final_tick_str().to_string();
        assert!(final_frame.contains('\u{2717}'), "{final_frame:?} should contain an x");
        assert!(final_frame.contains("\u{1b}[31m"), "{final_frame:?} should be red");
    }

    #[tokio::test]
    async fn stage_passes_through_an_ok_result() {
        let result: Result<i32, &str> = stage("t", async { Ok(42) }).await;
        assert_eq!(result, Ok(42));
    }

    #[tokio::test]
    async fn stage_passes_through_an_err_result_instead_of_swallowing_it() {
        let result: Result<i32, &str> = stage("t", async { Err("boom") }).await;
        assert_eq!(result, Err("boom"));
    }

    #[test]
    fn scoped_line_starts_with_a_twelve_hour_clock_timestamp() {
        let line = format_scoped_line("ADC", '>', "start", "msg");
        let line = line.trim_start_matches("\u{1b}[90m");
        let stamp = line.strip_prefix('[').and_then(|rest| rest.split_once(']')).unwrap().0;
        let (clock, meridiem) = stamp.split_once(' ').unwrap();
        assert!(matches!(meridiem, "AM" | "PM"), "unexpected stamp: {stamp}");
        let parts: Vec<&str> = clock.split(':').collect();
        assert_eq!(parts.len(), 3, "unexpected stamp: {stamp}");
        assert!(parts.iter().all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_digit())));
    }
}
