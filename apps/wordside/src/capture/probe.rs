//! Recoverable UIA/text reader and isolated clipboard backup/restore. The parent owns the transaction.
use super::{
    selection::Selection,
    windows_text::{selected_text_diagnosed, ProviderDiagnostics, TextRequest},
};
use ::windows::{
    core::Interface,
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
                COINIT_MULTITHREADED,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
        },
        UI::{
            Accessibility::{CUIAutomation, IUIAutomation, IUIAutomation2},
            WindowsAndMessaging::{
                MsgWaitForMultipleObjects, PeekMessageW, MSG, PM_NOREMOVE, QS_ALLINPUT,
            },
        },
    },
};
use serde::{Deserialize, Serialize};
use std::os::windows::{io::AsRawHandle, process::CommandExt};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{channel, Receiver},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
const PREFIX: &str = "WORDSIDEPROBE ";
#[derive(Clone, Serialize, Deserialize)]
pub struct ProbeRequest {
    pub serial: u64,
    pub text: TextRequest,
}
#[derive(Serialize, Deserialize)]
pub struct ProbeResult {
    pub serial: u64,
    pub selection: Selection,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default)]
    native_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_detail: Option<ProviderDiagnostics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clipboard_read: Option<super::windows_copy::ReadDiagnostics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard_sequence: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clipboard_failure: Option<super::windows_copy::BackupFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clipboard_ole_formats: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clipboard_restore: Option<super::windows_copy::RestoreState>,
    /// Where the source reported the word, read with it. Never part of the diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub located: Option<super::Located>,
}
impl ProbeResult {
    fn selection(serial: u64, selection: Selection) -> Self {
        Self {
            serial,
            selection,
            retryable: false,
            native_verified: false,
            provider_detail: None,
            clipboard_read: None,
            clipboard_sequence: None,
            clipboard_failure: None,
            clipboard_ole_formats: None,
            clipboard_restore: None,
            located: None,
        }
    }
}
struct Job(HANDLE);
impl Job {
    fn own(child: &Child) -> Result<Self, String> {
        unsafe {
            let handle = CreateJobObjectW(None, None).map_err(|_| "Create selection job")?;
            let job = Self(handle);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as _,
                std::mem::size_of_val(&info) as u32,
            )
            .map_err(|_| "Configure selection job")?;
            AssignProcessToJobObject(handle, HANDLE(child.as_raw_handle()))
                .map_err(|_| "Own selection helper")?;
            Ok(job)
        }
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
struct Helper {
    child: Child,
    input: ChildStdin,
    replies: Receiver<Result<ProbeResult, ()>>,
    reader: Option<JoinHandle<()>>,
    _job: Option<Job>,
}
impl Helper {
    fn spawn(program: &std::path::Path, args: &[String]) -> Result<Self, String> {
        let mut child = Command::new(program)
            .args(args)
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "Start selection helper")?;
        let job = match Job::own(&child) {
            Ok(job) => job,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        let input = child.stdin.take().ok_or("Helper input")?;
        let output = child.stdout.take().ok_or("Helper output")?;
        let (tx, replies) = channel();
        let reader = thread::spawn(move || {
            let mut output = BufReader::new(output);
            loop {
                let mut line = Vec::new();
                match output.by_ref().take(8192).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if line.len() >= 8192 && !line.ends_with(b"\n") {
                    let _ = tx.send(Err(()));
                    break;
                }
                if let Some(json) = line.strip_prefix(PREFIX.as_bytes()) {
                    let value = serde_json::from_slice(json).map_err(|_| ());
                    let failed = value.is_err();
                    if tx.send(value).is_err() || failed {
                        break;
                    }
                }
            }
        });
        Ok(Self {
            child,
            input,
            replies,
            reader: Some(reader),
            _job: Some(job),
        })
    }
    fn exchange(
        &mut self,
        request: &ProbeRequest,
        latest: &AtomicU64,
        timeout: Duration,
    ) -> Option<ProbeResult> {
        let payload = serde_json::to_vec(request).ok()?;
        if self
            .input
            .write_all(&payload)
            .and_then(|_| self.input.write_all(b"\n"))
            .and_then(|_| self.input.flush())
            .is_err()
        {
            return Some(ProbeResult::selection(
                request.serial,
                Selection::ReadError("Selection helper input".into()),
            ));
        }
        let until = Instant::now() + timeout;
        loop {
            if latest.load(Ordering::SeqCst) != request.serial {
                return None;
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Some(ProbeResult::selection(request.serial, Selection::Timeout));
            }
            match self
                .replies
                .recv_timeout(remaining.min(Duration::from_millis(15)))
            {
                Ok(Ok(reply)) if reply.serial == request.serial => return Some(reply),
                Ok(_) => {
                    return Some(ProbeResult::selection(
                        request.serial,
                        Selection::ReadError("Selection helper response".into()),
                    ))
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Some(ProbeResult::selection(
                        request.serial,
                        Selection::ReadError("Selection helper exited".into()),
                    ))
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
    #[cfg(test)]
    fn execute(
        &mut self,
        request: &ProbeRequest,
        latest: &AtomicU64,
        timeout: Duration,
    ) -> Option<Selection> {
        self.exchange(request, latest, timeout)
            .map(|reply| reply.selection)
    }
}
impl Drop for Helper {
    fn drop(&mut self) {
        self._job.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}
/// How long the clipboard backup may take before the lookup gives up on borrowing it.
const BACKUP_BUDGET: Duration = Duration::from_millis(1500);
struct Work {
    request: ProbeRequest,
    guard: Option<(Arc<AtomicU64>, u64)>,
    release: Option<super::timing::Activity>,
    verify: bool,
    deadline: Option<Instant>,
    point: Option<(i32, i32)>,
}
fn observation_budget(deadline: Option<Instant>, now: Instant) -> Option<Duration> {
    let remaining = deadline?.saturating_duration_since(now);
    (!remaining.is_zero()).then_some(remaining.min(Duration::from_millis(200)))
}
fn retry_allowed(selection: &Selection, input_attempted: bool) -> bool {
    // A new provider/helper must pass every protection and source check again.
    // A failed read itself never grants permission to copy.
    !input_attempted
        && matches!(
            selection,
            Selection::NoSelection
                | Selection::SourceMismatch
                | Selection::Timeout
                | Selection::ReadError(_)
        )
}
// When the clipboard could not be borrowed and nothing was typed or copied, it is
// exactly as it was. Rather than no lookup at all, use the word UI Automation already
// read (browsers, Word); it only lacks the copy's confirmation.
fn unverified_word(
    outcome: &Option<Selection>,
    provided: &Option<Selection>,
    input_attempted: bool,
) -> Option<Selection> {
    match (outcome, provided) {
        (Some(Selection::ClipboardUnavailable), Some(word @ Selection::Word(_)))
            if !input_attempted =>
        {
            Some(word.clone())
        }
        _ => None,
    }
}
/// The provider's place for its word, kept only when the answer is still that word: the
/// copy check confirmed it, or there was none. A different word from the copy has no place.
fn keep_located(
    located: Option<super::Located>,
    provided: Option<&Selection>,
    answer: &Selection,
) -> Option<super::Located> {
    located.filter(|_| matches!(answer, Selection::Word(_)) && provided == Some(answer))
}
// Resolve read-only provider paths before a single optional copy transaction.
fn read_provider(
    request: &ProbeRequest,
    point: Option<(i32, i32)>,
    current: impl Fn() -> bool,
    mut read: impl FnMut(&ProbeRequest) -> Option<ProbeResult>,
) -> Option<ProbeResult> {
    if !current() {
        return None;
    }
    let focused = read(request)?;
    if !current() {
        return None;
    }
    if let Some((x, y)) = point.filter(|_| {
        matches!(
            request.text.origin,
            super::windows_text::TextOrigin::Focused
        ) && matches!(
            focused.selection,
            Selection::Unsupported | Selection::Unreported
        )
    }) {
        let mut pointer = request.clone();
        pointer.text.origin = super::windows_text::TextOrigin::Pointer(x, y);
        let answer = read(&pointer)?;
        if !current() {
            return None;
        }
        // A second provider finding no range cannot erase a positively read-only
        // document's unreported selection. It still needs the one copy check.
        // Explicit protection/source/access failures remain authoritative.
        return Some(
            if matches!(
                answer.selection,
                Selection::NoSelection | Selection::Unsupported | Selection::Unreported
            ) {
                focused
            } else {
                answer
            },
        );
    }
    Some(focused)
}
#[derive(Default)]
struct Mailbox {
    pending: Option<Work>,
    observed: Option<Work>,
    closed: bool,
}
pub struct Worker {
    mailbox: Arc<(Mutex<Mailbox>, Condvar)>,
    latest: Arc<AtomicU64>,
    observed_latest: Arc<AtomicU64>,
    observations: Receiver<ProbeResult>,
    join: Option<JoinHandle<()>>,
}
impl Worker {
    pub fn new(status_path: std::path::PathBuf) -> (Self, Receiver<ProbeResult>) {
        Self::start_recorded(
            std::env::current_exe().unwrap_or_default(),
            vec!["--wordside-selection-helper".into()],
            Duration::from_millis(900),
            Duration::from_secs(5),
            Some(status_path),
        )
    }
    #[cfg(test)]
    fn start(
        program: std::path::PathBuf,
        args: Vec<String>,
        timeout: Duration,
        idle: Duration,
    ) -> (Self, Receiver<ProbeResult>) {
        Self::start_recorded(program, args, timeout, idle, None)
    }
    fn start_recorded(
        program: std::path::PathBuf,
        args: Vec<String>,
        timeout: Duration,
        idle: Duration,
        status_path: Option<std::path::PathBuf>,
    ) -> (Self, Receiver<ProbeResult>) {
        let mailbox = Arc::new((Mutex::new(Mailbox::default()), Condvar::new()));
        let latest = Arc::new(AtomicU64::new(0));
        let observed_latest = Arc::new(AtomicU64::new(0));
        let observed_current = observed_latest.clone();
        let (observed_tx, observations) = channel();
        let work = mailbox.clone();
        let current = latest.clone();
        let (tx, answers) = channel();
        let join = thread::spawn(move || {
            let mut helper: Option<Helper> = None;
            let mut backup_helper: Option<Helper> = None;
            let recorder = super::diagnostics::FailureRecorder::new(status_path);
            loop {
                let (lock, wake) = &*work;
                let mut guard = lock.lock().unwrap();
                while guard.pending.is_none() && guard.observed.is_none() && !guard.closed {
                    let (state, wait) = wake.wait_timeout(guard, idle).unwrap();
                    guard = state;
                    if wait.timed_out() {
                        helper = None;
                        backup_helper = None;
                    }
                }
                if guard.closed {
                    break;
                }
                let work_item = guard
                    .pending
                    .take()
                    .or_else(|| guard.observed.take())
                    .unwrap();
                let request = work_item.request;
                drop(guard);
                let observing = matches!(
                    request.text.origin,
                    super::windows_text::TextOrigin::ObservedClipboard(_)
                );
                let active = if observing {
                    &observed_current
                } else {
                    &current
                };
                if active.load(Ordering::SeqCst) != request.serial
                    || work_item
                        .guard
                        .as_ref()
                        .is_some_and(|(generation, expected)| {
                            generation.load(Ordering::SeqCst) != *expected
                        })
                {
                    continue;
                }
                let started = Instant::now();
                if observing && observation_budget(work_item.deadline, started).is_none() {
                    continue;
                }
                let mut report = super::diagnostics::FailureReport::new();
                let mut input_attempted = false;
                if helper.is_none() {
                    match Helper::spawn(&program, &args) {
                        Ok(value) => helper = Some(value),
                        Err(error) => {
                            let mut reply =
                                ProbeResult::selection(request.serial, Selection::ReadError(error));
                            reply.retryable = !observing
                                && work_item.verify
                                && retry_allowed(&reply.selection, false);
                            if !observing {
                                report.provider = "read_error";
                                report.finish(&recorder, Some(&reply.selection), started);
                            }
                            let _ = if observing {
                                observed_tx.send(reply)
                            } else {
                                tx.send(reply)
                            };
                            continue;
                        }
                    }
                }
                if observing {
                    // Passive copy-on-select reads used to run on the hotkey coordinator.
                    // Serialize them with our transactions here, in a killable helper, so a
                    // stalled delayed-rendering provider cannot swallow later key presses.
                    let Some(budget) = observation_budget(work_item.deadline, Instant::now())
                    else {
                        continue;
                    };
                    let reply = helper.as_mut().unwrap().exchange(&request, active, budget);
                    if reply.as_ref().is_none_or(|reply| {
                        matches!(
                            reply.selection,
                            Selection::Timeout | Selection::ReadError(_)
                        )
                    }) {
                        helper = None;
                    }
                    if active.load(Ordering::SeqCst) == request.serial
                        && !work_item
                            .guard
                            .as_ref()
                            .is_some_and(|(generation, expected)| {
                                generation.load(Ordering::SeqCst) != *expected
                            })
                    {
                        if let Some(reply) = reply {
                            let _ = observed_tx.send(reply);
                        }
                    }
                    continue;
                }
                let provider = read_provider(
                    &request,
                    work_item.point,
                    || {
                        current.load(Ordering::SeqCst) == request.serial
                            && work_item
                                .guard
                                .as_ref()
                                .is_none_or(|(generation, expected)| {
                                    generation.load(Ordering::SeqCst) == *expected
                                })
                    },
                    |request| {
                        helper.as_mut().unwrap().exchange(
                            request,
                            &current,
                            timeout.saturating_sub(started.elapsed()),
                        )
                    },
                );
                let native_verified = provider.as_ref().is_some_and(|reply| reply.native_verified);
                let located = provider.as_ref().and_then(|reply| reply.located);
                report.provider_detail = provider.as_ref().and_then(|reply| reply.provider_detail);
                let mut outcome = provider.map(|reply| reply.selection);
                if outcome.is_none()
                    || matches!(outcome, Some(Selection::Timeout | Selection::ReadError(_)))
                {
                    helper = None;
                }
                report.provider = super::diagnostics::code(outcome.as_ref());
                let provided = outcome.clone();
                if work_item.verify
                    && !native_verified
                    && outcome
                        .as_ref()
                        .is_some_and(super::copy_policy::should_verify)
                {
                    let valid = || {
                        current.load(Ordering::SeqCst) == request.serial
                            && work_item
                                .guard
                                .as_ref()
                                .is_some_and(|(generation, expected)| {
                                    generation.load(Ordering::SeqCst) == *expected
                                })
                    };
                    // Backup collection can itself invoke delayed rendering in another app.
                    // Isolate it before issuing any copy; keep it alive while the text reader
                    // is disposable, then request bounded restoration through its own channel.
                    if !valid() {
                        report.finish(&recorder, None, started);
                        continue;
                    }
                    // All passive reads and copy/restore now run on this same worker.
                    // There is no clipboard API on the hotkey coordinator and no concurrent
                    // passive materialization during a backup/copy/restore transaction.
                    if !valid() {
                        report.finish(&recorder, None, started);
                        continue;
                    }
                    report.phase = super::diagnostics::Phase::Backup;
                    if backup_helper.is_none() {
                        backup_helper = Helper::spawn(&program, &args).ok();
                    }
                    let mut backup_request = request.clone();
                    backup_request.text.origin = super::windows_text::TextOrigin::Backup;
                    // Backing up asks the source of the clipboard to render every format:
                    // Explorer for copied files, a browser for its page data. That took
                    // close to 600 ms on a busy machine, where the address bar (no
                    // UI Automation word to fall back on) then could not be read at all.
                    let prepared = backup_helper.as_mut().and_then(|backup| {
                        backup.exchange(&backup_request, &current, BACKUP_BUDGET)
                    });
                    report.backup = prepared.as_ref().and_then(|reply| reply.clipboard_failure);
                    outcome = if let Some(before) =
                        prepared.as_ref().and_then(|reply| reply.clipboard_sequence)
                    {
                        report.phase = super::diagnostics::Phase::Copy;
                        let read_detail = std::cell::Cell::new(None);
                        let verified = super::windows_copy::verify(
                            &request.text,
                            before,
                            valid,
                            || {
                                work_item
                                    .release
                                    .as_ref()
                                    .and_then(super::timing::Activity::stamp)
                            },
                            |sequence, access| {
                                if helper.is_none() {
                                    helper = Helper::spawn(&program, &args).ok();
                                }
                                let Some(reader) = helper.as_mut() else {
                                    return Some(super::copy_policy::CopiedText {
                                        selection: Selection::CopyUnavailable,
                                        sequence: None,
                                    });
                                };
                                let mut copy_request = request.clone();
                                copy_request.text.origin = match access {
                                    super::windows_copy::CopyAccess::SourceOwned => {
                                        super::windows_text::TextOrigin::Clipboard(sequence)
                                    }
                                    super::windows_copy::CopyAccess::Pebrel => {
                                        super::windows_text::TextOrigin::PebrelClipboard(sequence)
                                    }
                                };
                                // Once copying has started, cancellation suppresses publication but
                                // must not discard materialization metadata needed for restoration.
                                let cleanup_serial = AtomicU64::new(request.serial);
                                let result = reader.exchange(
                                    &copy_request,
                                    &cleanup_serial,
                                    Duration::from_millis(350),
                                );
                                if result.as_ref().is_none_or(|reply| {
                                    matches!(
                                        reply.selection,
                                        Selection::Timeout | Selection::ReadError(_)
                                    )
                                }) {
                                    helper = None;
                                }
                                result.map(|reply| {
                                    read_detail.set(reply.clipboard_read);
                                    super::copy_policy::CopiedText {
                                        selection: reply.selection,
                                        sequence: reply.clipboard_sequence,
                                    }
                                })
                            },
                            |sequence, access| {
                                let Some(backup) = backup_helper.as_mut() else {
                                    return None;
                                };
                                let mut restore_request = request.clone();
                                restore_request.text.origin = match access {
                                    super::windows_copy::CopyAccess::SourceOwned => {
                                        super::windows_text::TextOrigin::Restore(sequence)
                                    }
                                    super::windows_copy::CopyAccess::Pebrel => {
                                        super::windows_text::TextOrigin::PebrelRestore(sequence)
                                    }
                                };
                                // Restoration must run even after the original serial was cancelled.
                                let cleanup_serial = AtomicU64::new(request.serial);
                                let result = backup.exchange(
                                    &restore_request,
                                    &cleanup_serial,
                                    Duration::from_millis(800),
                                );
                                let state = result.and_then(|reply| {
                                    matches!(reply.selection, Selection::NoSelection)
                                        .then_some(reply.clipboard_restore)
                                        .flatten()
                                });
                                if state.is_none() {
                                    backup_helper = None;
                                }
                                state
                            },
                        );
                        input_attempted = verified.diagnostics.input_attempted();
                        report.copy_read = read_detail.get();
                        report.copy = Some(verified.diagnostics);
                        verified.selection
                    } else {
                        let failure = prepared.map(|reply| reply.selection);
                        if failure.is_none()
                            || matches!(failure, Some(Selection::Timeout | Selection::ReadError(_)))
                        {
                            backup_helper = None;
                        }
                        // A backup that ran out of time leaves a current request as
                        // unanswered as a refused one; only a superseded one is silent.
                        (failure.is_some() || valid()).then_some(Selection::ClipboardUnavailable)
                    };
                    if let Some(word) = unverified_word(&outcome, &provided, input_attempted) {
                        report.unverified = true;
                        outcome = Some(word);
                    }
                }
                report.request_current = Some(current.load(Ordering::SeqCst) == request.serial);
                report.input_current = Some(work_item.guard.as_ref().is_none_or(
                    |(generation, expected)| generation.load(Ordering::SeqCst) == *expected,
                ));
                report.finish(&recorder, outcome.as_ref(), started);
                // A source/focus check can reject a copy between coordinator polls. If
                // this serial is still current, silence would strand its awaiting request.
                // A superseded request or invalid input guard may be discarded; an
                // otherwise current request must always receive a terminal reply.
                if current.load(Ordering::SeqCst) == request.serial {
                    let mut reply = ProbeResult::selection(
                        request.serial,
                        outcome.unwrap_or(Selection::SourceMismatch),
                    );
                    reply.retryable =
                        work_item.verify && retry_allowed(&reply.selection, input_attempted);
                    reply.located = keep_located(located, provided.as_ref(), &reply.selection);
                    let _ = tx.send(reply);
                }
            }
        });
        (
            Self {
                mailbox,
                latest,
                observed_latest,
                observations,
                join: Some(join),
            },
            answers,
        )
    }
    #[cfg(test)]
    pub fn submit(&self, request: ProbeRequest) {
        self.enqueue(Work {
            request,
            guard: None,
            release: None,
            verify: false,
            deadline: None,
            point: None,
        });
    }
    #[cfg(test)]
    pub fn submit_verified(
        &self,
        request: ProbeRequest,
        guard: Option<(Arc<AtomicU64>, u64)>,
        release: Option<super::timing::Activity>,
    ) {
        self.submit_verified_at(request, guard, release, None);
    }
    pub fn submit_verified_at(
        &self,
        request: ProbeRequest,
        guard: Option<(Arc<AtomicU64>, u64)>,
        release: Option<super::timing::Activity>,
        point: Option<(i32, i32)>,
    ) {
        self.enqueue(Work {
            request,
            verify: guard.is_some(),
            point,
            guard,
            release,
            deadline: None,
        });
    }
    pub fn observe_clipboard(
        &self,
        text: TextRequest,
        guard: Option<(Arc<AtomicU64>, u64)>,
        deadline: Instant,
    ) -> u64 {
        let mut mailbox = self.mailbox.0.lock().unwrap();
        let serial = self
            .observed_latest
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        mailbox.observed = Some(Work {
            request: ProbeRequest { serial, text },
            guard,
            release: None,
            verify: false,
            deadline: Some(deadline),
            point: None,
        });
        self.mailbox.1.notify_one();
        serial
    }
    pub fn observed(&self) -> impl Iterator<Item = ProbeResult> + '_ {
        self.observations.try_iter()
    }
    pub fn cancel_observed(&self, serial: u64) {
        let _ = self.observed_latest.compare_exchange(
            serial,
            serial.wrapping_add(1),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        let mut mailbox = self.mailbox.0.lock().unwrap();
        if mailbox
            .observed
            .as_ref()
            .is_some_and(|work| work.request.serial == serial)
        {
            mailbox.observed = None;
        }
        self.mailbox.1.notify_one();
    }
    fn enqueue(&self, work: Work) {
        let mut guard = self.mailbox.0.lock().unwrap();
        self.latest.store(work.request.serial, Ordering::SeqCst);
        guard.pending = Some(work);
        self.mailbox.1.notify_one();
    }
    pub fn cancel(&self, serial: u64) {
        let mut guard = self.mailbox.0.lock().unwrap();
        self.latest.store(serial, Ordering::SeqCst);
        guard.pending = None;
        self.mailbox.1.notify_one();
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.latest.fetch_add(1, Ordering::SeqCst);
        self.observed_latest.fetch_add(1, Ordering::SeqCst);
        self.mailbox.0.lock().unwrap().closed = true;
        self.mailbox.1.notify_one();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
fn serve(
    mut read: impl FnMut(&IUIAutomation, &TextRequest, &mut ProviderDiagnostics) -> Selection,
) {
    unsafe {
        let mut com_initialized = false;
        {
            // Clipboard-only helpers must not start UI Automation. Cold UIA activation
            // could consume their backup deadline even when the clipboard is simple.
            let mut automation: Option<IUIAutomation> = None;
            let stdin = std::io::stdin();
            let mut input = stdin.lock();
            let mut backup: Option<super::windows_copy::Backup> = None;
            loop {
                let mut line = Vec::new();
                if input
                    .by_ref()
                    .take(4096)
                    .read_until(b'\n', &mut line)
                    .ok()
                    .filter(|n| *n > 0)
                    .is_none()
                    || line.len() >= 4096
                {
                    break;
                }
                let Ok(request) = serde_json::from_slice::<ProbeRequest>(&line) else {
                    break;
                };
                let reply = match request.text.origin {
                    super::windows_text::TextOrigin::Backup => {
                        let clipboard_failure = match super::windows_copy::Backup::take() {
                            Ok(value) => {
                                backup = Some(value);
                                None
                            }
                            Err(error) => {
                                backup = None;
                                Some(error)
                            }
                        };
                        ProbeResult {
                            serial: request.serial,
                            retryable: false,
                            native_verified: false,
                            provider_detail: None,
                            clipboard_read: None,
                            selection: if backup.is_some() {
                                Selection::NoSelection
                            } else {
                                Selection::ClipboardUnavailable
                            },
                            clipboard_sequence: backup.as_ref().map(|value| value.before),
                            clipboard_failure,
                            clipboard_ole_formats: backup.as_ref().map(|value| value.ole_formats),
                            clipboard_restore: None,
                            located: None,
                        }
                    }
                    super::windows_text::TextOrigin::Restore(sequence)
                    | super::windows_text::TextOrigin::PebrelRestore(sequence) => {
                        let state = backup.take().and_then(|mut value| {
                            if matches!(
                                request.text.origin,
                                super::windows_text::TextOrigin::PebrelRestore(_)
                            ) {
                                value
                                    .restore_scoped(
                                        sequence,
                                        &request.text,
                                        super::windows_copy::CopyAccess::Pebrel,
                                    )
                                    .ok()
                            } else {
                                value.restore(sequence, &request.text).ok()
                            }
                        });
                        let mut reply = ProbeResult::selection(
                            request.serial,
                            if state.is_some() {
                                Selection::NoSelection
                            } else {
                                Selection::ClipboardRestoreFailed
                            },
                        );
                        reply.clipboard_restore = state;
                        reply
                    }
                    super::windows_text::TextOrigin::Clipboard(sequence)
                    | super::windows_text::TextOrigin::ObservedClipboard(sequence)
                    | super::windows_text::TextOrigin::PebrelClipboard(sequence) => {
                        let mut detail = super::windows_copy::ReadDiagnostics::default();
                        let copied = if matches!(
                            request.text.origin,
                            super::windows_text::TextOrigin::PebrelClipboard(_)
                        ) {
                            super::windows_copy::read_pebrel(&request.text, sequence, &mut detail)
                        } else if matches!(
                            request.text.origin,
                            super::windows_text::TextOrigin::ObservedClipboard(_)
                        ) {
                            super::windows_copy::read_observed(&request.text, sequence, &mut detail)
                        } else {
                            super::windows_copy::read_copied(&request.text, sequence, &mut detail)
                        };
                        ProbeResult {
                            serial: request.serial,
                            retryable: false,
                            native_verified: false,
                            provider_detail: None,
                            clipboard_read: Some(detail),
                            selection: copied.selection,
                            clipboard_sequence: copied.sequence,
                            clipboard_failure: None,
                            clipboard_ole_formats: None,
                            clipboard_restore: None,
                            located: None,
                        }
                    }
                    _ => {
                        let mut detail = ProviderDiagnostics::default();
                        let native =
                            super::windows_text::native_selection(&request.text, &mut detail);
                        if let Some(selection) = native {
                            let mut reply = ProbeResult::selection(request.serial, selection);
                            reply.native_verified = matches!(reply.selection, Selection::Word(_));
                            let detail = detail.completed(&reply.selection);
                            reply.located = detail.located;
                            // A RichEdit can't say where its selection is; UI Automation can.
                            // Only asked once the word is read, only for its place, and never
                            // at the word's expense: if UI Automation won't start or answers
                            // slowly, the word goes out without a place.
                            if let (Selection::Word(word), None) = (&reply.selection, reply.located)
                            {
                                if start_automation(&mut automation, &mut com_initialized) {
                                    reply.located = automation.as_ref().and_then(|automation| {
                                        locate_native(automation, request.text.focus, word)
                                    });
                                }
                            }
                            reply.provider_detail = Some(detail);
                            reply
                        } else {
                            if !start_automation(&mut automation, &mut com_initialized) {
                                break;
                            }
                            let mut reply = ProbeResult::selection(
                                request.serial,
                                match automation.as_ref() {
                                    Some(automation) => {
                                        read(automation, &request.text, &mut detail)
                                    }
                                    None => {
                                        Selection::ReadError("Start selection automation".into())
                                    }
                                },
                            );
                            let detail = detail.completed(&reply.selection);
                            reply.located = detail.located;
                            reply.provider_detail = Some(detail);
                            reply
                        }
                    }
                };
                let Ok(json) = serde_json::to_string(&reply) else {
                    break;
                };
                let mut output = std::io::stdout().lock();
                if writeln!(output, "{PREFIX}{json}")
                    .and_then(|_| output.flush())
                    .is_err()
                {
                    break;
                }
            }
        }
        if com_initialized {
            CoUninitialize();
        }
    }
}
/// How long UI Automation may take over the place of a word already read natively: each
/// call, and all of them together.
const LOCATE_CALL_MS: u32 = 100;
const LOCATE_BUDGET: Duration = Duration::from_millis(150);
unsafe fn locate_native(
    automation: &IUIAutomation,
    focus: isize,
    word: &str,
) -> Option<super::Located> {
    let deadline = Instant::now() + LOCATE_BUDGET;
    let timed = automation.cast::<IUIAutomation2>().ok();
    if let Some(timed) = &timed {
        let _ = timed.SetTransactionTimeout(LOCATE_CALL_MS);
    }
    let located = automation
        .ElementFromHandle(::windows::Win32::Foundation::HWND(focus as *mut _))
        .ok()
        .and_then(|element| super::windows_text::located_in(&element, word, deadline));
    if let Some(timed) = &timed {
        let _ = timed.SetTransactionTimeout(500);
    }
    located
}
/// Starts UI Automation in the helper once. False when COM itself won't start, which ends
/// the helper; a failed UI Automation start leaves `automation` empty.
unsafe fn start_automation(
    automation: &mut Option<IUIAutomation>,
    com_initialized: &mut bool,
) -> bool {
    if automation.is_some() {
        return true;
    }
    if !*com_initialized {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() {
            *com_initialized = true;
        } else {
            return false;
        }
    }
    if let Ok(created) =
        CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
    {
        if let Ok(timed) = created.cast::<IUIAutomation2>() {
            let _ = timed.SetConnectionTimeout(500);
            let _ = timed.SetTransactionTimeout(500);
        }
        *automation = Some(created);
    }
    true
}
pub fn helper_entry() -> bool {
    if std::env::args().nth(1).as_deref() != Some("--wordside-selection-helper") {
        return false;
    }
    started();
    serve(selected_text_diagnosed);
    true
}
/// Tells Windows the helper is up. Until a new GUI process first looks for window messages,
/// Windows counts it as still starting and shows the "working in background" pointer (a
/// circle by the arrow) for up to about 7 s. The helper never reads messages, so every start
/// left that circle turning; hover lookup hides it with the other pointers and it showed
/// when they came back. Waiting for messages for no time at all ends it (a look with
/// `PeekMessageW` alone does not: measured with `WaitForInputIdle`, which stayed timed out).
fn started() {
    unsafe {
        let mut message = MSG::default();
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
        let _ = MsgWaitForMultipleObjects(None, false, 0, QS_ALLINPUT);
    }
}
#[cfg(test)]
mod tests {
    // Catches a helper protocol change that an older or newer helper can't read: a reply
    // without `located` still parses, and one with it keeps it.
    #[test]
    fn located_is_optional_on_the_helper_protocol() {
        let old: ProbeResult =
            serde_json::from_str(r#"{"serial":3,"selection":{"kind":"word","detail":"runtime"}}"#)
                .unwrap();
        assert_eq!(old.located, None);
        let mut reply = ProbeResult::selection(4, Selection::Word("runtime".into()));
        assert!(!serde_json::to_string(&reply).unwrap().contains("located"));
        let located = super::super::Located {
            word: Some(super::super::ScreenRect {
                left: 1,
                top: 2,
                right: 3,
                bottom: 4,
            }),
            field: None,
        };
        reply.located = Some(located);
        let back: ProbeResult =
            serde_json::from_str(&serde_json::to_string(&reply).unwrap()).unwrap();
        assert_eq!(back.located, Some(located));
    }

    use super::super::windows_text::{tests::ExternalFixture, TextOrigin};
    use super::*;
    #[test]
    #[ignore = "isolated helper entry used by recovery tests"]
    fn helper_process() {
        serve(|automation, request, detail| {
            if request.pid == u32::MAX {
                thread::sleep(Duration::from_secs(60));
            }
            selected_text_diagnosed(automation, request, detail)
        });
    }
    #[test]
    #[ignore = "live fixture: opens native windows and a helper process; run by hand"]
    fn hung_helper_is_reaped_and_next_real_selection_recovers() {
        let fixture = ExternalFixture::new();
        let (worker, answers) = Worker::start(
            std::env::current_exe().unwrap(),
            vec![
                "--ignored".into(),
                "--exact".into(),
                "capture::probe::tests::helper_process".into(),
                "--nocapture".into(),
            ],
            Duration::from_millis(1200),
            Duration::from_millis(200),
        );
        let request = |serial, pid| ProbeRequest {
            serial,
            text: TextRequest {
                pid,
                window: fixture.edit,
                origin: TextOrigin::Window,
                focus: 0,
            },
        };
        worker.submit(request(1, u32::MAX));
        assert_eq!(
            answers
                .recv_timeout(Duration::from_secs(4))
                .unwrap()
                .selection,
            Selection::Timeout
        );
        worker.submit(request(2, fixture.pid));
        assert_eq!(
            answers
                .recv_timeout(Duration::from_secs(4))
                .unwrap()
                .selection,
            Selection::Word("terminal".into())
        );
        thread::sleep(Duration::from_millis(300));
        worker.submit(request(3, fixture.pid));
        assert_eq!(
            answers
                .recv_timeout(Duration::from_secs(4))
                .unwrap()
                .selection,
            Selection::Word("terminal".into())
        );
        // Superseding a blocked request hard-stops it instead of waiting for its deadline.
        worker.submit(request(4, u32::MAX));
        thread::sleep(Duration::from_millis(150));
        let at = Instant::now();
        worker.submit(request(5, fixture.pid));
        let reply = answers.recv_timeout(Duration::from_secs(4)).unwrap();
        assert_eq!(reply.serial, 5);
        assert_eq!(reply.selection, Selection::Word("terminal".into()));
        assert!(at.elapsed() < Duration::from_millis(1200));
        worker.submit(ProbeRequest {
            serial: 6,
            text: TextRequest {
                pid: fixture.pid,
                window: fixture.rename,
                origin: TextOrigin::Window,
                focus: 0,
            },
        });
        let reply = answers.recv_timeout(Duration::from_secs(4)).unwrap();
        assert_eq!(reply.serial, 6);
        assert_eq!(
            reply.selection,
            Selection::Word("runtime".into()),
            "the recovered helper must support ordinary rename EDIT controls"
        );
        drop(worker);
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::super::windows_text::TextOrigin;
    use super::*;
    fn request(serial: u64, pid: u32, origin: TextOrigin) -> ProbeRequest {
        ProbeRequest {
            serial,
            text: TextRequest {
                pid,
                window: 0,
                focus: 0,
                origin,
            },
        }
    }
    fn arguments() -> Vec<String> {
        vec![
            "--ignored".into(),
            "--exact".into(),
            "capture::probe::protocol_tests::protocol_process".into(),
            "--nocapture".into(),
        ]
    }
    // Private synthetic IPC peer only: no COM, window, clipboard, hook or input API.
    #[test]
    #[ignore = "synthetic subprocess for protocol/recovery tests"]
    fn protocol_process() {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let request: ProbeRequest = serde_json::from_str(&line.unwrap()).unwrap();
            if request.text.pid == u32::MAX {
                thread::sleep(Duration::from_secs(60));
            }
            let mut reply =
                ProbeResult::selection(request.serial, Selection::Word("runtime".into()));
            if request.text.pid == 42 {
                reply.native_verified = true;
            }
            if request.text.pid == 46 {
                reply.located = Some(super::super::Located {
                    word: Some(super::super::ScreenRect {
                        left: 10,
                        top: 20,
                        right: 60,
                        bottom: 38,
                    }),
                    field: None,
                });
            }
            if request.text.pid == 43 {
                reply.selection = Selection::ReadError("Synthetic provider restart".into());
            }
            if request.text.pid == 44 {
                reply.selection = Selection::SourceMismatch;
                reply.provider_detail = Some(ProviderDiagnostics {
                    rejected_at: Some(
                        super::super::windows_text::ProviderRejection::UiaFocusChanged,
                    ),
                    ancestor_count: 9,
                    located: None,
                });
            }
            match request.text.origin {
                TextOrigin::Backup => {
                    reply.selection = Selection::NoSelection;
                    reply.clipboard_sequence = Some(77);
                }
                TextOrigin::Restore(sequence) | TextOrigin::PebrelRestore(sequence) => {
                    reply.selection = Selection::NoSelection;
                    reply.clipboard_restore = Some(if sequence.is_some() {
                        super::super::windows_copy::RestoreState::Restored
                    } else {
                        super::super::windows_copy::RestoreState::Skipped
                    });
                }
                TextOrigin::Clipboard(sequence)
                | TextOrigin::ObservedClipboard(sequence)
                | TextOrigin::PebrelClipboard(sequence) => {
                    reply.clipboard_sequence = Some(sequence.wrapping_add(1))
                }
                _ => {}
            }
            if request.text.pid == 45 {
                reply.selection = Selection::SourceMismatch;
                reply.clipboard_sequence = None;
                reply.clipboard_read = Some(super::super::windows_copy::ReadDiagnostics {
                    rejected_at: Some(super::super::windows_copy::ReadRejection::SequenceChanged),
                    sequence_matches_before_read: Some(false),
                    source_owner_before_read: Some(true),
                    ..Default::default()
                });
            }
            println!("{PREFIX}{}", serde_json::to_string(&reply).unwrap());
            std::io::stdout().flush().unwrap();
        }
    }

    // Catches the worker rebuilding its answer and losing the provider's place, which left
    // every card placed by the point however well the source reported the word.
    #[test]
    fn the_providers_place_reaches_the_answer() {
        let (worker, answers) = Worker::start(
            std::env::current_exe().unwrap(),
            arguments(),
            Duration::from_millis(300),
            Duration::from_millis(300),
        );
        worker.submit(request(1, 46, TextOrigin::Focused));
        let answer = answers.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(answer.selection, Selection::Word("runtime".into()));
        assert_eq!(
            answer.located.and_then(|located| located.word),
            Some(super::super::ScreenRect {
                left: 10,
                top: 20,
                right: 60,
                bottom: 38
            })
        );
    }
    #[test]
    fn a_place_stays_only_with_the_word_it_was_read_with() {
        let place = Some(super::super::Located::default());
        let runtime = Selection::Word("runtime".into());
        let terminal = Selection::Word("terminal".into());
        assert_eq!(keep_located(place, Some(&runtime), &runtime), place);
        assert_eq!(
            keep_located(place, Some(&runtime), &terminal),
            None,
            "the copy disagreed"
        );
        assert_eq!(
            keep_located(place, Some(&Selection::Unsupported), &runtime),
            None,
            "the word came from the copy alone"
        );
        assert_eq!(
            keep_located(place, Some(&runtime), &Selection::SourceMismatch),
            None
        );
        assert_eq!(keep_located(None, Some(&runtime), &runtime), None);
    }
    #[test]
    fn pebrel_scoped_clipboard_modes_roundtrip_without_widening_standard_origins() {
        let mut peer = Helper::spawn(&std::env::current_exe().unwrap(), &arguments()).unwrap();
        let serial = AtomicU64::new(9);
        for origin in [
            TextOrigin::Clipboard(11),
            TextOrigin::ObservedClipboard(11),
            TextOrigin::PebrelClipboard(11),
        ] {
            let reply = peer
                .exchange(&request(9, 1, origin), &serial, Duration::from_secs(2))
                .unwrap();
            assert_eq!(reply.clipboard_sequence, Some(12));
        }
        for origin in [
            TextOrigin::Restore(Some(11)),
            TextOrigin::PebrelRestore(Some(11)),
        ] {
            let reply = peer
                .exchange(&request(9, 1, origin), &serial, Duration::from_secs(2))
                .unwrap();
            assert_eq!(
                reply.clipboard_restore,
                Some(super::super::windows_copy::RestoreState::Restored)
            );
        }
    }
    #[test]
    fn provider_rejection_metadata_survives_helper_ipc_without_recording_selection_or_identity() {
        let temp = tempfile::tempdir().unwrap();
        let status = temp.path().join("capture-status.json");
        let (worker, answers) = Worker::start_recorded(
            std::env::current_exe().unwrap(),
            arguments(),
            Duration::from_millis(300),
            Duration::from_millis(300),
            Some(status.clone()),
        );
        worker.submit(request(1, 44, TextOrigin::Focused));
        assert_eq!(
            answers
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .selection,
            Selection::SourceMismatch
        );
        let raw = std::fs::read_to_string(status).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            saved["provider_detail"],
            serde_json::json!({"rejected_at":"uia_focus_changed","ancestor_count":9})
        );
        assert_eq!(saved["request_current"], true);
        assert_eq!(saved["input_current"], true);
        assert!(saved.get("copy").is_none());
        assert!(raw.len() < 4096);
        for private in ["runtime", "serial", "window", "focus_id", "pid"] {
            assert!(!raw.contains(private));
        }
        assert!(
            serde_json::from_value::<ProviderDiagnostics>(
                serde_json::json!({"rejected_at":"PRIVATE_WORD","ancestor_count":9})
            )
            .is_err(),
            "provider reasons are a fixed enum, never raw text"
        );
    }
    #[test]
    fn copied_reader_rejection_metadata_survives_ipc_without_selection_or_identity() {
        let mut helper = Helper::spawn(&std::env::current_exe().unwrap(), &arguments()).unwrap();
        let latest = AtomicU64::new(1);
        let reply = helper
            .exchange(
                &request(1, 45, TextOrigin::Clipboard(11)),
                &latest,
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(reply.selection, Selection::SourceMismatch);
        assert_eq!(reply.clipboard_sequence, None);
        let temp = tempfile::tempdir().unwrap();
        let status = temp.path().join("capture-status.json");
        let mut report = super::super::diagnostics::FailureReport::new();
        report.provider = "word";
        report.phase = super::super::diagnostics::Phase::Copy;
        report.copy_read = reply.clipboard_read;
        report.finish(
            &super::super::diagnostics::FailureRecorder::new(Some(status.clone())),
            Some(&reply.selection),
            Instant::now(),
        );
        let raw = std::fs::read_to_string(status).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            saved["copy_read"],
            serde_json::json!({"rejected_at":"sequence_changed","materialization_started":false,"sequence_matches_before_read":false,"source_owner_before_read":true})
        );
        for private in [
            "runtime",
            "serial",
            "window",
            "focus_id",
            "pid",
            "clipboard_sequence",
        ] {
            assert!(!raw.contains(private));
        }
        assert!(raw.len() < 4096);
        assert!(
            serde_json::from_value::<super::super::windows_copy::ReadDiagnostics>(
                serde_json::json!({"rejected_at":"PRIVATE_WORD","materialization_started":false})
            )
            .is_err()
        );
        let old: ProbeResult = serde_json::from_value(
            serde_json::json!({"serial":1,"selection":{"kind":"source_mismatch"}}),
        )
        .unwrap();
        assert_eq!(
            old.clipboard_read, None,
            "older helper replies remain compatible"
        );
    }
    #[test]
    fn manual_provider_empty_pointer_preserves_document_verification_but_not_denials() {
        for first in [Selection::Unreported, Selection::Unsupported] {
            for second in [
                Selection::NoSelection,
                Selection::Unsupported,
                Selection::Unreported,
            ] {
                let request = request(1, 42, TextOrigin::Focused);
                let mut calls = 0;
                let result = read_provider(
                    &request,
                    Some((40, 10)),
                    || true,
                    |request| {
                        calls += 1;
                        Some(ProbeResult::selection(
                            request.serial,
                            if calls == 1 {
                                first.clone()
                            } else {
                                second.clone()
                            },
                        ))
                    },
                )
                .unwrap();
                assert_eq!(calls, 2);
                assert_eq!(result.selection, first);
                assert!(super::super::copy_policy::should_verify(&result.selection));
            }
            for denied in [
                Selection::Protected,
                Selection::AccessDenied,
                Selection::SourceMismatch,
                Selection::InvalidWord,
            ] {
                let request = request(1, 42, TextOrigin::Focused);
                let mut calls = 0;
                let result = read_provider(
                    &request,
                    Some((40, 10)),
                    || true,
                    |request| {
                        calls += 1;
                        Some(ProbeResult::selection(
                            request.serial,
                            if calls == 1 {
                                first.clone()
                            } else {
                                denied.clone()
                            },
                        ))
                    },
                )
                .unwrap();
                assert_eq!(
                    result.selection, denied,
                    "pointer refusal cannot be replaced by the earlier result"
                );
            }
        }
    }
    #[test]
    fn manual_provider_exact_selection_and_empty_editor_never_borrow_pointer() {
        for first in [
            Selection::Word("runtime".into()),
            Selection::NoSelection,
            Selection::Protected,
            Selection::AccessDenied,
            Selection::SourceMismatch,
            Selection::InvalidWord,
        ] {
            let request = request(1, 42, TextOrigin::Focused);
            let mut calls = 0;
            let result = read_provider(
                &request,
                Some((40, 10)),
                || true,
                |request| {
                    calls += 1;
                    Some(ProbeResult::selection(request.serial, first.clone()))
                },
            )
            .unwrap();
            assert_eq!(calls, 1);
            assert_eq!(result.selection, first);
        }
    }
    #[test]
    fn manual_provider_new_input_before_or_during_read_never_grants_pointer_or_copy() {
        let request = request(1, 42, TextOrigin::Focused);
        let mut calls = 0;
        assert!(read_provider(
            &request,
            Some((40, 10)),
            || false,
            |_| {
                calls += 1;
                None
            }
        )
        .is_none());
        assert_eq!(calls, 0);
        let current = std::cell::Cell::new(true);
        assert!(read_provider(
            &request,
            Some((40, 10)),
            || current.get(),
            |request| {
                calls += 1;
                current.set(false);
                Some(ProbeResult::selection(
                    request.serial,
                    Selection::Unsupported,
                ))
            }
        )
        .is_none());
        assert_eq!(calls, 1);
    }
    #[test]
    fn manual_regression_bound_selection_position_is_read_before_copy() {
        let request = request(1, 42, TextOrigin::Focused);
        let mut paths = Vec::new();
        let result = read_provider(
            &request,
            Some((40, 10)),
            || true,
            |request| {
                paths.push(request.text.origin);
                let selection = if matches!(request.text.origin, TextOrigin::Pointer(40, 10)) {
                    Selection::Word("runtime".into())
                } else {
                    Selection::Unsupported
                };
                Some(ProbeResult::selection(request.serial, selection))
            },
        )
        .unwrap();
        assert_eq!(result.selection,Selection::Word("runtime".into()),"manual lookup must use the same authorized selection position as automatic lookup, before copying");
        assert_eq!(paths.len(), 2);
    }
    #[test]
    fn capture_race_native_selection_completes_without_clipboard_backup_or_input() {
        let (worker, answers) = Worker::start(
            std::env::current_exe().unwrap(),
            arguments(),
            Duration::from_millis(300),
            Duration::from_millis(300),
        );
        // HWND=0 would reject a real copy transaction; native provenance must keep
        // this path independent of any backup, clipboard state or synthetic input.
        worker.submit_verified(
            request(1, 42, TextOrigin::Focused),
            Some((Arc::new(AtomicU64::new(0)), 0)),
            None,
        );
        let reply = answers.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(reply.selection, Selection::Word("runtime".into()));
        assert!(!reply.retryable);
    }
    #[test]
    fn notepad_regression_source_rejection_completes_the_current_request_without_a_second_hotkey() {
        let (worker, answers) = Worker::start(
            std::env::current_exe().unwrap(),
            arguments(),
            Duration::from_millis(300),
            Duration::from_millis(300),
        );
        let generation = Arc::new(AtomicU64::new(0));
        // The private peer supplies a synthetic backup. PID zero makes the native
        // transaction reject before sending input or accessing the system clipboard.
        worker.submit_verified(
            request(1, 0, TextOrigin::Focused),
            Some((generation.clone(), 0)),
            Some(super::super::timing::Activity::default()),
        );
        let reply = answers
            .recv_timeout(Duration::from_secs(3))
            .expect("an unchanged serial must receive a terminal result after source rejection");
        assert_eq!(reply.serial, 1);
        assert_eq!(reply.selection, Selection::SourceMismatch);
        assert!(
            reply.retryable,
            "source rejection before copying can be re-read"
        );
        worker.submit(request(2, 1, TextOrigin::Focused));
        assert_eq!(
            answers
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .selection,
            Selection::Word("runtime".into())
        );
    }
    #[test]
    fn zotero_regression_provider_error_can_restart_without_copy_authorization() {
        let (worker, answers) = Worker::start(
            std::env::current_exe().unwrap(),
            arguments(),
            Duration::from_millis(300),
            Duration::from_millis(300),
        );
        let guard = Arc::new(AtomicU64::new(0));
        worker.submit_verified(
            request(1, 43, TextOrigin::Focused),
            Some((guard.clone(), 0)),
            None,
        );
        let reply = answers.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(reply.selection, Selection::ReadError(_)));
        assert!(
            reply.retryable,
            "a provider failure before any copy may be read once again"
        );
        assert!(
            !super::super::copy_policy::should_verify(&reply.selection),
            "the error itself must never authorize a copy"
        );
        worker.submit_verified(request(2, 42, TextOrigin::Focused), Some((guard, 0)), None);
        let reply = answers.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(reply.selection, Selection::Word("runtime".into()));
        assert!(!reply.retryable);
    }
    #[test]
    fn zotero_regression_helper_start_failure_has_a_terminal_retryable_reply() {
        let absent = std::env::current_exe()
            .unwrap()
            .with_file_name("wordside-absent-synthetic-helper.exe");
        assert!(!absent.exists());
        let (worker, answers) = Worker::start(
            absent,
            vec![],
            Duration::from_millis(300),
            Duration::from_millis(300),
        );
        worker.submit_verified(
            request(1, 43, TextOrigin::Focused),
            Some((Arc::new(AtomicU64::new(0)), 0)),
            None,
        );
        let reply = answers.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(reply.selection, Selection::ReadError(_)));
        assert!(reply.retryable);
    }
    #[test]
    fn notepad_regression_copy_attempts_never_authorize_another_transaction() {
        for selection in [
            Selection::NoSelection,
            Selection::SourceMismatch,
            Selection::Timeout,
            Selection::ReadError("provider".into()),
        ] {
            assert!(retry_allowed(&selection, false));
            assert!(
                !retry_allowed(&selection, true),
                "a copied/partially copied/timed-out read must never repeat the copy or backup"
            );
        }
        for selection in [
            Selection::Protected,
            Selection::AccessDenied,
            Selection::InvalidWord,
            Selection::ClipboardRestoreFailed,
            Selection::CopyUnavailable,
        ] {
            assert!(!retry_allowed(&selection, false));
        }
    }
    #[test]
    fn unborrowable_clipboard_falls_back_to_the_read_word_only_when_untouched() {
        let word = Some(Selection::Word("record".into()));
        let unavailable = Some(Selection::ClipboardUnavailable);
        assert_eq!(
            unverified_word(&unavailable, &word, false),
            Some(Selection::Word("record".into()))
        );
        // Once a copy key was sent the clipboard was borrowed; its result stands.
        assert_eq!(unverified_word(&unavailable, &word, true), None);
        // Nothing to fall back to: the provider had no word.
        for provided in [
            Some(Selection::Unsupported),
            Some(Selection::Unreported),
            None,
        ] {
            assert_eq!(unverified_word(&unavailable, &provided, false), None);
        }
        // Any other outcome is the copy's own answer (or a cancellation).
        for outcome in [
            Some(Selection::CopyUnavailable),
            Some(Selection::ClipboardRestoreFailed),
            Some(Selection::InvalidWord),
            Some(Selection::Word("recorded".into())),
            None,
        ] {
            assert_eq!(unverified_word(&outcome, &word, false), None);
        }
    }
    #[test]
    fn restore_peer_preserves_completed_and_safely_skipped_states() {
        use super::super::windows_copy::RestoreState;
        let mut peer = Helper::spawn(&std::env::current_exe().unwrap(), &arguments()).unwrap();
        let latest = AtomicU64::new(1);
        for (sequence, state) in [
            (Some(78), RestoreState::Restored),
            (None, RestoreState::Skipped),
        ] {
            let reply = peer
                .exchange(
                    &request(1, 1, TextOrigin::Restore(sequence)),
                    &latest,
                    Duration::from_secs(2),
                )
                .unwrap();
            assert_eq!(reply.selection, Selection::NoSelection);
            assert_eq!(reply.clipboard_restore, Some(state));
        }
    }
    #[test]
    fn blocked_backup_peer_is_reaped_before_copy_and_next_peer_recovers() {
        let program = std::env::current_exe().unwrap();
        let latest = AtomicU64::new(1);
        let mut peer = Helper::spawn(&program, &arguments()).unwrap();
        let at = Instant::now();
        let reply = peer
            .exchange(
                &request(1, u32::MAX, TextOrigin::Backup),
                &latest,
                Duration::from_millis(150),
            )
            .unwrap();
        assert_eq!(reply.selection, Selection::Timeout);
        assert_eq!(reply.clipboard_sequence, None);
        drop(peer);
        assert!(at.elapsed() < Duration::from_secs(2));
        let mut peer = Helper::spawn(&program, &arguments()).unwrap();
        let reply = peer
            .exchange(
                &request(1, 1, TextOrigin::Backup),
                &latest,
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(reply.clipboard_sequence, Some(77));
        assert_eq!(
            peer.execute(
                &request(1, 1, TextOrigin::Restore(Some(78))),
                &latest,
                Duration::from_secs(2)
            ),
            Some(Selection::NoSelection)
        );
    }
    #[test]
    fn separate_reader_cancellation_does_not_destroy_backup_and_cleanup_ignores_old_serial() {
        let program = std::env::current_exe().unwrap();
        let serial = AtomicU64::new(3);
        let mut backup = Helper::spawn(&program, &arguments()).unwrap();
        assert_eq!(
            backup
                .exchange(
                    &request(3, 1, TextOrigin::Backup),
                    &serial,
                    Duration::from_secs(2)
                )
                .unwrap()
                .clipboard_sequence,
            Some(77)
        );
        let mut reader = Helper::spawn(&program, &arguments()).unwrap();
        assert_eq!(
            reader.execute(
                &request(3, u32::MAX, TextOrigin::Clipboard(78)),
                &serial,
                Duration::from_millis(150)
            ),
            Some(Selection::Timeout)
        );
        drop(reader);
        serial.store(4, Ordering::SeqCst);
        let cleanup = AtomicU64::new(3);
        assert_eq!(
            backup.execute(
                &request(3, 1, TextOrigin::Restore(Some(78))),
                &cleanup,
                Duration::from_secs(2)
            ),
            Some(Selection::NoSelection)
        );
    }
    #[test]
    fn copied_text_reply_preserves_the_final_materialized_sequence() {
        let mut reader = Helper::spawn(&std::env::current_exe().unwrap(), &arguments()).unwrap();
        let serial = AtomicU64::new(5);
        serial.store(6, Ordering::SeqCst); // The UI has already cancelled request 5.
        let cleanup_serial = AtomicU64::new(5);
        let reply = reader
            .exchange(
                &request(5, 1, TextOrigin::Clipboard(78)),
                &cleanup_serial,
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(reply.selection, Selection::Word("runtime".into()));
        assert_eq!(reply.clipboard_sequence, Some(79));
        assert_ne!(
            reply.serial,
            serial.load(Ordering::SeqCst),
            "cancelled results are cleanup evidence only"
        );
    }
    #[test]
    fn helper_start_failure_replaces_the_previous_failure_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("capture-status.json");
        std::fs::write(&path, "previous_failure").unwrap();
        let (worker, answers) = Worker::start_recorded(
            temp.path().join("missing-helper.exe"),
            arguments(),
            Duration::from_millis(300),
            Duration::from_millis(300),
            Some(path.clone()),
        );
        worker.submit(request(1, 1, TextOrigin::Focused));
        assert!(matches!(
            answers
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .selection,
            Selection::ReadError(_)
        ));
        let saved = std::fs::read_to_string(path).unwrap();
        let report: serde_json::Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(report["phase"], "provider");
        assert_eq!(report["provider"], "read_error");
        assert_eq!(report["outcome"], "read_error");
        assert!(!saved.contains("missing-helper"));
    }
    #[test]
    fn passive_budget_never_restarts_the_original_gesture_deadline() {
        let now = Instant::now();
        assert_eq!(
            observation_budget(Some(now + Duration::from_millis(350)), now),
            Some(Duration::from_millis(200))
        );
        assert_eq!(
            observation_budget(
                Some(now + Duration::from_millis(350)),
                now + Duration::from_millis(340)
            ),
            Some(Duration::from_millis(10))
        );
        assert_eq!(observation_budget(Some(now), now), None);
        assert_eq!(observation_budget(None, now), None);
    }
    #[test]
    fn passive_task_expiring_behind_a_blocked_lookup_is_not_sent_to_the_peer() {
        let (worker, answers) = Worker::start(
            std::env::current_exe().unwrap(),
            arguments(),
            Duration::from_millis(250),
            Duration::from_millis(300),
        );
        worker.submit(request(1, u32::MAX, TextOrigin::Focused));
        thread::sleep(Duration::from_millis(50));
        worker.observe_clipboard(
            request(0, 1, TextOrigin::ObservedClipboard(7)).text,
            None,
            Instant::now() + Duration::from_millis(30),
        );
        assert_eq!(
            answers
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .selection,
            Selection::Timeout
        );
        worker.submit(request(2, 1, TextOrigin::Focused));
        assert_eq!(
            answers.recv_timeout(Duration::from_secs(3)).unwrap().serial,
            2
        );
        thread::sleep(Duration::from_millis(100));
        assert_eq!(
            worker.observed().count(),
            0,
            "an expired queued observation must not send a provider request or reply"
        );
    }
    #[test]
    fn blocked_passive_provider_does_not_block_enqueue_and_next_lookup_recovers() {
        let (worker, answers) = Worker::start(
            std::env::current_exe().unwrap(),
            arguments(),
            Duration::from_millis(300),
            Duration::from_millis(300),
        );
        let at = Instant::now();
        let token = worker.observe_clipboard(
            request(0, u32::MAX, TextOrigin::ObservedClipboard(7)).text,
            None,
            Instant::now() + Duration::from_millis(350),
        );
        assert!(
            at.elapsed() < Duration::from_millis(100),
            "coordinator only queues; it never calls a clipboard provider"
        );
        thread::sleep(Duration::from_millis(50));
        worker.submit(request(1, 1, TextOrigin::Focused));
        let reply = answers.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(reply.serial, 1);
        assert_eq!(reply.selection, Selection::Word("runtime".into()));
        let observed: Vec<_> = worker.observed().collect();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].serial, token);
        assert_eq!(observed[0].selection, Selection::Timeout);
    }
    #[test]
    fn obsolete_passive_read_is_cancelled_without_cancelling_the_new_hotkey() {
        let (worker, answers) = Worker::start(
            std::env::current_exe().unwrap(),
            arguments(),
            Duration::from_millis(300),
            Duration::from_millis(300),
        );
        let token = worker.observe_clipboard(
            request(0, u32::MAX, TextOrigin::ObservedClipboard(7)).text,
            None,
            Instant::now() + Duration::from_millis(350),
        );
        thread::sleep(Duration::from_millis(50));
        worker.cancel_observed(token);
        worker.submit(request(1, 1, TextOrigin::Focused));
        assert_eq!(
            answers
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .selection,
            Selection::Word("runtime".into())
        );
        assert_eq!(worker.observed().count(), 0);
        let token = worker.observe_clipboard(
            request(0, 1, TextOrigin::ObservedClipboard(8)).text,
            None,
            Instant::now() + Duration::from_millis(350),
        );
        let until = Instant::now() + Duration::from_secs(2);
        let reply = loop {
            if let Some(reply) = worker.observed().next() {
                break reply;
            }
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(reply.serial, token);
        assert_eq!(reply.clipboard_sequence, Some(9));
    }
    #[test]
    fn normal_worker_survives_timeout_without_native_fixture_or_desktop() {
        let (worker, answers) = Worker::start(
            std::env::current_exe().unwrap(),
            arguments(),
            Duration::from_millis(200),
            Duration::from_millis(300),
        );
        worker.submit(request(1, u32::MAX, TextOrigin::Focused));
        assert_eq!(
            answers
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .selection,
            Selection::Timeout
        );
        worker.submit(request(2, 1, TextOrigin::Focused));
        let reply = answers.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(reply.serial, 2);
        assert_eq!(reply.selection, Selection::Word("runtime".into()));
    }
}
