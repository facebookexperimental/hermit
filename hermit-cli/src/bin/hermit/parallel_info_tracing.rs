/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Explicit owned-file logger. Complete INFO records keep their original span
//! snapshots and bytes until the controller publishes them. Other loggers do
//! not construct this subscriber or install its process-local emitter.

use std::io;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use hermit::Backend;
use hermit::liteinst_record::EVENT_BYTES;
use hermit::liteinst_record::FormatterLimits;
use hermit::liteinst_record::RecordStatus;
use hermit::liteinst_record::SPAN_BYTES;
use hermit::liteinst_record::record_layer_with_failure_and_ansi;
use tracing::Level;
use tracing::Subscriber;
use tracing::metadata::LevelFilter;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

type Emitter = Arc<dyn Fn(&[u8]) -> io::Result<()> + Send + Sync>;
type Failure = Arc<dyn Fn(&str) + Send + Sync>;

struct Output<W> {
    writer: Arc<Mutex<W>>,
    failure: Failure,
}

impl<W> Clone for Output<W> {
    fn clone(&self) -> Self {
        Self {
            writer: self.writer.clone(),
            failure: self.failure.clone(),
        }
    }
}

impl<W: Write> Output<W> {
    fn write_record(&self, bytes: &[u8]) -> io::Result<()> {
        // Release the destination lock before notifying the failure channel.
        let result = match self.writer.lock() {
            Ok(mut writer) => writer.write_all(bytes),
            Err(_) => Err(io::Error::other("parallel-info-writer-poisoned")),
        };
        result.inspect_err(|error| {
            (self.failure)(&format!("parallel-info-write-failed: {error}"));
        })
    }
}

impl<W: Write> Write for Output<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_record(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let result = match self.writer.lock() {
            Ok(mut writer) => writer.flush(),
            Err(_) => Err(io::Error::other("parallel-info-writer-poisoned")),
        };
        result.inspect_err(|error| {
            (self.failure)(&format!("parallel-info-flush-failed: {error}"));
        })
    }
}

fn subscriber<W: Write + Send + 'static>(
    filter: EnvFilter,
    writer: W,
    ansi: bool,
    failure: Failure,
) -> io::Result<(impl Subscriber + Send + Sync, Emitter, RecordStatus)> {
    // RecordStatus covers the complete INFO formatter. Keep writer failures
    // too: a failed committed/non-INFO write may later recover, and an empty
    // health request must not erase that earlier loss.
    let first_failure: Arc<OnceLock<String>> = Arc::new(OnceLock::new());
    let retained_failure = first_failure.clone();
    let notify_failure = failure;
    let failure: Failure = Arc::new(move |reason| {
        let _ = retained_failure.set(reason.to_owned());
        notify_failure(reason);
    });
    let output = Output {
        writer: Arc::new(Mutex::new(writer)),
        failure: failure.clone(),
    };
    let immediate = output.clone();
    let failed_status: Arc<OnceLock<RecordStatus>> = Arc::new(OnceLock::new());
    let status_on_failure = failed_status.clone();
    let (info, status) = record_layer_with_failure_and_ansi(
        FormatterLimits::new(EVENT_BYTES, SPAN_BYTES)?,
        move |bytes| match detcore::parallel_info::retain_info(bytes)? {
            true => Ok(()),
            false => immediate.write_record(bytes),
        },
        move || {
            let cause = status_on_failure.get().and_then(RecordStatus::failure);
            failure(&format!("parallel-info-complete-record-failed: {cause:?}"));
        },
        ansi,
    );
    failed_status
        .set(status.clone())
        .map_err(|_| io::Error::other("parallel-info-status-installed-twice"))?;

    // The level split selects EVENTS only. Both layers still observe every
    // span admitted by the original global EnvFilter, including DEBUG parents
    // of INFO events and field updates before/after a retained event.
    let info = info.with_filter(filter_fn(|metadata| {
        !metadata.is_event() || *metadata.level() == Level::INFO
    }));
    let other_output = output.clone();
    let other = tracing_subscriber::fmt::layer()
        .with_writer(move || other_output.clone())
        .with_ansi(ansi)
        .with_filter(filter_fn(|metadata| {
            !metadata.is_event() || *metadata.level() != Level::INFO
        }));
    let subscriber = tracing_subscriber::registry()
        .with(info)
        .with(other)
        .with(filter);

    let committed_status = status.clone();
    let emitter: Emitter = Arc::new(move |bytes| {
        if let Some(cause) = committed_status.failure() {
            let reason = format!("parallel-info-publish-after-record-failure: {cause}");
            (output.failure)(&reason);
            return Err(io::Error::other(reason));
        }
        if let Some(cause) = first_failure.get() {
            return Err(io::Error::other(format!(
                "parallel-info-logger-failed: {cause}"
            )));
        }
        if bytes.is_empty() {
            // Explicit terminal health request, including an empty journal.
            // Flush the actual writer without formatting or emitting a record.
            return output.clone().flush();
        }
        // No Event reconstruction, filter rerun, mutable span lookup, or
        // retain_info call here: these are the exact already-enabled bytes.
        output.write_record(bytes)
    });
    Ok((subscriber, emitter, status))
}

/// Called only for Config::parallel_owned_files(), inside the execution's
/// container process. A second installation refuses rather than redirecting
/// pending records to another run's writer. Literal verify creates a separate
/// execution process for each leg; it does not reset this process-global sink.
pub(crate) fn init_owned_file_tracing<W: Write + Send + 'static>(
    level: Option<LevelFilter>,
    writer: W,
    backend: Backend,
    ansi: bool,
) -> io::Result<super::TracingGuard> {
    super::align_tracing_pid_baseline(backend);
    let failure: Failure = Arc::new(detcore::detlog::record_determinism_loss);
    let (subscriber, emitter, _status) = subscriber(
        super::env_filter(level.unwrap_or(super::DEFAULT_TRACE_LEVEL)),
        writer,
        ansi,
        failure,
    )?;
    subscriber.try_init().map_err(|error| {
        io::Error::other(format!("parallel-info-subscriber-install-failed: {error}"))
    })?;
    detcore::parallel_info::install_emitter(emitter)?;
    detcore::parallel_info::installed()?;
    Ok(super::TracingGuard::synchronous())
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::sync::Once;

    use super::*;

    #[derive(Clone, Default)]
    struct Bytes(Arc<Mutex<Vec<u8>>>);

    impl Write for Bytes {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn installed() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| detcore::parallel_info::installed().unwrap());
    }

    fn no_failure() -> Failure {
        Arc::new(|reason| panic!("unexpected failure: {reason}"))
    }

    #[test]
    fn retained_info_keeps_debug_span_snapshot_and_complete_bytes() {
        fn info_event() {
            tracing::info!(payload = "first\nsecond", "retained");
        }
        fn events(info: impl FnOnce()) {
            let span = tracing::debug_span!("owner", value = 1);
            let _entered = span.enter();
            info();
            span.record("value", 2);
            tracing::debug!("ordinary debug");
            tracing::warn!("ordinary warning");
        }
        let bodies = |bytes: &[u8]| -> Vec<String> {
            std::str::from_utf8(bytes)
                .unwrap()
                .lines()
                .map(|line| line.split_once(' ').unwrap().1.to_owned())
                .collect()
        };

        installed();
        let stock = Bytes::default();
        let stock_writer = stock.clone();
        let original = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("debug"))
            .with_writer(move || stock_writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(original, || events(info_event));
        let stock_bytes = stock.0.lock().unwrap().clone();
        let expected = bodies(&stock_bytes);
        assert_eq!(expected.len(), 3, "stock bytes: {stock_bytes:?}");

        let bytes = Bytes::default();
        let (subscriber, emit, status) =
            subscriber(EnvFilter::new("debug"), bytes.clone(), false, no_failure()).unwrap();
        let pending = detcore::parallel_info::PendingInfo::new().unwrap();
        tracing::subscriber::with_default(subscriber, || {
            events(|| {
                pending.during(info_event);
                let immediate = bytes.0.lock().unwrap().clone();
                assert!(immediate.is_empty(), "premature INFO bytes: {immediate:?}");
            });
        });
        let records = pending.seal().unwrap();
        assert_eq!(records.len(), 1, "retained records: {records:?}");
        let text = String::from_utf8(records[0].clone()).unwrap();
        assert!(text.contains(" INFO owner{value=1}:"), "{text}");
        assert!(!text.contains("value=2"), "{text}");
        assert!(text.contains("retained"), "{text}");
        assert!(text.contains("first"), "{text}");
        assert!(text.contains("second"), "{text}");
        let before = bytes.0.lock().unwrap().clone();
        let before_text = String::from_utf8(before.clone()).unwrap();
        // Stock DefaultFields::add_fields appends each update, rather than
        // replacing its earlier value. The retained INFO must still keep only
        // the original fields; later DEBUG/WARN keep the appended update.
        assert!(
            before_text.contains("DEBUG owner{value=1 value=2}:"),
            "{before_text}"
        );
        assert!(before_text.contains("ordinary warning"), "{before_text}");
        // Independent emissions differ in their host timestamp only. Compare
        // every remaining byte against stock, including both updated spans.
        assert_eq!(bodies(&records[0]), expected[..1]);
        assert_eq!(bodies(&before), expected[1..]);
        pending.check_sealed().unwrap();
        // Even inside another active collection, committed bytes bypass capture.
        let other = detcore::parallel_info::PendingInfo::new().unwrap();
        other.during(|| emit(&records[0]).unwrap());
        assert!(other.seal().unwrap().is_empty());
        assert_eq!(&bytes.0.lock().unwrap()[before.len()..], records[0]);
        assert!(status.failure().is_none());
    }

    fn events() {
        let span = tracing::debug_span!("root", counter = 7);
        let _entered = span.enter();
        tracing::debug!(target: "visible", "debug message");
        tracing::info!(target: "visible", number = 9, "info message");
        tracing::warn!(target: "visible", "warning message");
        tracing::error!(target: "visible", "error message");
        tracing::info!(target: "hidden", "must remain disabled");
        tracing::trace!(target: "visible", "must remain disabled too");
    }

    #[test]
    fn unscoped_levels_and_filter_match_stock_full_output() {
        let stock = Bytes::default();
        let stock_writer = stock.clone();
        let original = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("debug,hidden=off"))
            .with_writer(move || stock_writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(original, events);
        let actual = Bytes::default();
        let (subscriber, _, status) = subscriber(
            EnvFilter::new("debug,hidden=off"),
            actual.clone(),
            false,
            no_failure(),
        )
        .unwrap();
        tracing::subscriber::with_default(subscriber, events);
        // The independent emissions necessarily have different host timestamps.
        // This test compares every remaining byte; runtime comparison is still
        // the unmodified production full-observation comparator.
        let bodies = |output: &Bytes| -> Vec<String> {
            String::from_utf8(output.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(|line| line.split_once(' ').unwrap().1.to_owned())
                .collect()
        };
        let expected = bodies(&stock);
        assert_eq!(expected.len(), 4);
        assert_eq!(bodies(&actual), expected);
        assert!(status.failure().is_none());
    }

    #[test]
    fn formatter_failure_prevents_committed_publication() {
        struct Broken;
        impl fmt::Debug for Broken {
            fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
                Err(fmt::Error)
            }
        }
        let bytes = Bytes::default();
        let failures = Arc::new(Mutex::new(Vec::new()));
        let saved = failures.clone();
        let (subscriber, emit, status) = subscriber(
            EnvFilter::new("info"),
            bytes.clone(),
            false,
            Arc::new(move |reason| saved.lock().unwrap().push(reason.to_owned())),
        )
        .unwrap();
        tracing::subscriber::with_default(subscriber, || tracing::info!(bad = ?Broken));
        assert!(status.failure().is_some());
        assert!(bytes.0.lock().unwrap().is_empty());
        assert!(
            emit(b"")
                .unwrap_err()
                .to_string()
                .starts_with("parallel-info-publish-after-record-failure")
        );
        assert!(
            emit(b" INFO retained before failure\n")
                .unwrap_err()
                .to_string()
                .starts_with("parallel-info-publish-after-record-failure")
        );
        assert!(bytes.0.lock().unwrap().is_empty());
        assert!(
            failures
                .lock()
                .unwrap()
                .iter()
                .any(|reason| reason.starts_with("parallel-info-complete-record-failed"))
        );
    }

    #[test]
    fn empty_health_check_does_not_forget_a_recovered_writer_failure() {
        use std::sync::atomic::AtomicBool;
        use std::sync::atomic::Ordering;

        struct Recovering {
            fail: Arc<AtomicBool>,
            bytes: Bytes,
        }
        impl Write for Recovering {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.fail.swap(false, Ordering::SeqCst) {
                    Err(io::Error::other("injected owned-log write failure"))
                } else {
                    self.bytes.write(bytes)
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                self.bytes.flush()
            }
        }
        let fail = Arc::new(AtomicBool::new(false));
        let bytes = Bytes::default();
        let (subscriber, emit, status) = subscriber(
            EnvFilter::new("debug"),
            Recovering {
                fail: fail.clone(),
                bytes: bytes.clone(),
            },
            false,
            Arc::new(|_| {}),
        )
        .unwrap();
        emit(b"").unwrap();
        assert!(bytes.0.lock().unwrap().is_empty());
        fail.store(true, Ordering::SeqCst);
        tracing::subscriber::with_default(subscriber, || tracing::debug!("writer failure"));
        assert!(!fail.load(Ordering::SeqCst));
        assert!(
            status.failure().is_none(),
            "non-INFO failure is outside RecordStatus"
        );
        let before = bytes.0.lock().unwrap().clone();
        assert!(
            emit(b"")
                .unwrap_err()
                .to_string()
                .contains("parallel-info-write-failed")
        );
        assert_eq!(*bytes.0.lock().unwrap(), before);
    }

    #[test]
    fn empty_health_check_flush_failure_is_sticky() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        struct FlushFailsOnce(Arc<AtomicUsize>);
        impl Write for FlushFailsOnce {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                panic!("health check must not emit a record")
            }
            fn flush(&mut self) -> io::Result<()> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(io::Error::other("injected owned-log flush failure"))
                } else {
                    Ok(())
                }
            }
        }
        let flushes = Arc::new(AtomicUsize::new(0));
        let (_, emit, status) = subscriber(
            EnvFilter::new("info"),
            FlushFailsOnce(flushes.clone()),
            false,
            Arc::new(|_| {}),
        )
        .unwrap();
        assert!(
            emit(b"")
                .unwrap_err()
                .to_string()
                .contains("injected owned-log flush failure")
        );
        assert!(status.failure().is_none());
        assert_eq!(flushes.load(Ordering::SeqCst), 1);
        assert!(
            emit(b"")
                .unwrap_err()
                .to_string()
                .contains("parallel-info-flush-failed")
        );
        assert_eq!(
            flushes.load(Ordering::SeqCst),
            1,
            "do not retry a failed sink"
        );
    }

    #[test]
    fn sealed_scope_sink_error_does_not_escape_to_immediate_output() {
        installed();
        let pending = detcore::parallel_info::PendingInfo::new().unwrap();
        pending.seal().unwrap();
        let bytes = Bytes::default();
        let failures = Arc::new(Mutex::new(Vec::new()));
        let saved = failures.clone();
        let (subscriber, _, status) = subscriber(
            EnvFilter::new("info"),
            bytes.clone(),
            false,
            Arc::new(move |reason| saved.lock().unwrap().push(reason.to_owned())),
        )
        .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            pending.during(|| tracing::info!("late INFO"))
        });
        assert!(status.failure().is_some());
        assert!(bytes.0.lock().unwrap().is_empty());
        assert!(failures.lock().unwrap()[0].contains("parallel-info-after-seal"));
    }
}
