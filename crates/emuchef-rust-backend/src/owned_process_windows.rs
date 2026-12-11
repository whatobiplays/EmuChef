//! Native Windows process creation and pipe adapters for `owned_process`.
//!
//! A process is placed in a kill-on-close Job Object by `CreateProcessW` itself.
//! The parent retains that job handle until its output and process futures settle.
//! Pipe reads poll without blocking the async executor, while the shared supervisor
//! continues to enforce output limits and operation deadlines.

use std::ffi::c_void;
use std::future::Future;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::os::windows::process::ExitStatusExt;
use std::pin::Pin;
use std::process::ExitStatus;
use std::ptr::{null, null_mut};
use std::task::{Context, Poll};
use std::time::Duration;

use async_io::os::windows::Waitable;
use async_io::Timer;
use futures_lite::io::{AsyncRead, AsyncWrite};

use super::ProcessStdin;

type Handle = *mut c_void;
type Dword = u32;
type Bool = i32;

const FALSE: Bool = 0;
const TRUE: Bool = 1;
const ERROR_BROKEN_PIPE: i32 = 109;
const FILE_ATTRIBUTE_NORMAL: Dword = 0x0000_0080;
const GENERIC_READ: Dword = 0x8000_0000;
const HANDLE_FLAG_INHERIT: Dword = 0x0000_0001;
const DUPLICATE_SAME_ACCESS: Dword = 0x0000_0002;
const OPEN_EXISTING: Dword = 3;
const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
const PROC_THREAD_ATTRIBUTE_JOB_LIST: usize = 0x0002_000d;
const STARTF_USESTDHANDLES: Dword = 0x0000_0100;
const CREATE_UNICODE_ENVIRONMENT: Dword = 0x0000_0400;
const EXTENDED_STARTUPINFO_PRESENT: Dword = 0x0008_0000;
const CREATE_NEW_PROCESS_GROUP: Dword = 0x0000_0200;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: Dword = 0x0000_2000;
const WAIT_OBJECT_0: Dword = 0;
const WAIT_TIMEOUT: Dword = 258;
const PIPE_POLL_INTERVAL: Duration = Duration::from_millis(5);

#[repr(C)]
struct SecurityAttributes {
    length: Dword,
    security_descriptor: *mut c_void,
    inherit_handle: Bool,
}

#[repr(C)]
struct StartupInfoW {
    cb: Dword,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    x: Dword,
    y: Dword,
    x_size: Dword,
    y_size: Dword,
    x_count_chars: Dword,
    y_count_chars: Dword,
    fill_attribute: Dword,
    flags: Dword,
    show_window: u16,
    reserved2_size: u16,
    reserved2: *mut u8,
    std_input: Handle,
    std_output: Handle,
    std_error: Handle,
}

#[repr(C)]
struct StartupInfoExW {
    startup_info: StartupInfoW,
    attribute_list: *mut c_void,
}

#[repr(C)]
struct ProcessInformation {
    process: Handle,
    thread: Handle,
    process_id: Dword,
    thread_id: Dword,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: Dword,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: Dword,
    affinity: usize,
    priority_class: Dword,
    scheduling_class: Dword,
}

#[repr(C)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(handle: Handle) -> Bool;
    fn CreateFileW(
        file_name: *const u16,
        desired_access: Dword,
        share_mode: Dword,
        security_attributes: *const c_void,
        creation_disposition: Dword,
        flags_and_attributes: Dword,
        template_file: Handle,
    ) -> Handle;
    fn CreateJobObjectW(security_attributes: *mut SecurityAttributes, name: *const u16) -> Handle;
    fn CreatePipe(
        read_pipe: *mut Handle,
        write_pipe: *mut Handle,
        pipe_attributes: *mut SecurityAttributes,
        size: Dword,
    ) -> Bool;
    fn CreateProcessW(
        application_name: *const u16,
        command_line: *mut u16,
        process_attributes: *mut SecurityAttributes,
        thread_attributes: *mut SecurityAttributes,
        inherit_handles: Bool,
        creation_flags: Dword,
        environment: *const c_void,
        current_directory: *const u16,
        startup_info: *mut StartupInfoW,
        process_information: *mut ProcessInformation,
    ) -> Bool;
    fn DeleteProcThreadAttributeList(attribute_list: *mut c_void);
    fn DuplicateHandle(
        source_process: Handle,
        source_handle: Handle,
        target_process: Handle,
        target_handle: *mut Handle,
        desired_access: Dword,
        inherit_handle: Bool,
        options: Dword,
    ) -> Bool;
    fn GetCurrentProcess() -> Handle;
    fn GetExitCodeProcess(process: Handle, exit_code: *mut Dword) -> Bool;
    fn InitializeProcThreadAttributeList(
        attribute_list: *mut c_void,
        attribute_count: Dword,
        flags: Dword,
        size: *mut usize,
    ) -> Bool;
    fn PeekNamedPipe(
        pipe: Handle,
        buffer: *mut c_void,
        buffer_size: Dword,
        bytes_read: *mut Dword,
        total_bytes_available: *mut Dword,
        bytes_left_this_message: *mut Dword,
    ) -> Bool;
    fn ReadFile(
        file: Handle,
        buffer: *mut c_void,
        bytes_to_read: Dword,
        bytes_read: *mut Dword,
        overlapped: *mut c_void,
    ) -> Bool;
    fn SetHandleInformation(object: Handle, mask: Dword, flags: Dword) -> Bool;
    fn QueryInformationJobObject(
        job: Handle,
        information_class: i32,
        information: *mut c_void,
        information_length: Dword,
        return_length: *mut Dword,
    ) -> Bool;
    fn SetInformationJobObject(
        job: Handle,
        information_class: i32,
        information: *const c_void,
        information_length: Dword,
    ) -> Bool;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> Bool;
    fn UpdateProcThreadAttribute(
        attribute_list: *mut c_void,
        flags: Dword,
        attribute: usize,
        value: *mut c_void,
        size: usize,
        previous_value: *mut c_void,
        return_size: *mut usize,
    ) -> Bool;
    fn WaitForSingleObject(handle: Handle, milliseconds: Dword) -> Dword;
    fn WriteFile(
        file: Handle,
        buffer: *const c_void,
        bytes_to_write: Dword,
        bytes_written: *mut Dword,
        overlapped: *mut c_void,
    ) -> Bool;
}

/// Owns the process and kill-on-close job until the shared supervisor settles.
/// Closing the job bounds local process ownership; a host exit result does not
/// establish whether a remote device accepted or completed an operation.
pub(super) struct WindowsChild {
    job: OwnedHandle,
    process: Waitable<OwnedHandle>,
}

impl WindowsChild {
    pub(super) fn job_is_empty(&self) -> io::Result<bool> {
        job_is_empty(&self.job)
    }

    pub(super) fn try_status(&mut self) -> io::Result<Option<ExitStatus>> {
        let result = unsafe { WaitForSingleObject(self.process.as_raw_handle() as Handle, 0) };
        match result {
            WAIT_OBJECT_0 => get_exit_status(self.process.as_raw_handle() as Handle).map(Some),
            WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(super) fn kill(&mut self) -> io::Result<()> {
        if unsafe { TerminateJobObject(self.job.as_raw_handle() as Handle, 1) } == FALSE {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub(super) async fn status(&mut self) -> io::Result<ExitStatus> {
        self.process.ready().await?;
        let status = get_exit_status(self.process.as_raw_handle() as Handle)?;
        if !self.job_is_empty().unwrap_or(false) {
            let _ = self.kill();
        }
        Ok(status)
    }
}

fn job_is_empty(job: &OwnedHandle) -> io::Result<bool> {
    #[repr(C)]
    #[derive(Default)]
    struct BasicAccounting {
        total_user_time: i64,
        total_kernel_time: i64,
        period_user_time: i64,
        period_kernel_time: i64,
        total_page_fault_count: u32,
        total_processes: u32,
        active_processes: u32,
        total_terminated_processes: u32,
    }
    const JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION: i32 = 1;
    let mut accounting = BasicAccounting::default();
    let status = unsafe {
        QueryInformationJobObject(
            job.as_raw_handle() as Handle,
            JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION,
            (&mut accounting as *mut BasicAccounting).cast(),
            std::mem::size_of::<BasicAccounting>() as Dword,
            null_mut(),
        )
    };
    if status == FALSE {
        Err(io::Error::last_os_error())
    } else {
        Ok(accounting.active_processes == 0)
    }
}

pub(super) struct WindowsPipeReader {
    handle: Option<OwnedHandle>,
    wait_timer: Option<Pin<Box<Timer>>>,
}

impl AsyncRead for WindowsPipeReader {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buffer.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let Some(handle) = this.handle.as_ref() else {
            return Poll::Ready(Ok(0));
        };
        let raw_handle = handle.as_raw_handle() as Handle;

        loop {
            let mut available = 0;
            let peeked = unsafe {
                PeekNamedPipe(
                    raw_handle,
                    null_mut(),
                    0,
                    null_mut(),
                    &mut available,
                    null_mut(),
                )
            };
            if peeked == FALSE {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_BROKEN_PIPE) {
                    this.handle.take();
                    return Poll::Ready(Ok(0));
                }
                return Poll::Ready(Err(error));
            }

            if available > 0 {
                let requested = available.min(buffer.len().min(Dword::MAX as usize) as Dword);
                let mut read = 0;
                let result = unsafe {
                    ReadFile(
                        raw_handle,
                        buffer.as_mut_ptr().cast(),
                        requested,
                        &mut read,
                        null_mut(),
                    )
                };
                if result == FALSE {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() == Some(ERROR_BROKEN_PIPE) {
                        this.handle.take();
                        return Poll::Ready(Ok(0));
                    }
                    return Poll::Ready(Err(error));
                }
                this.wait_timer = None;
                return Poll::Ready(Ok(read as usize));
            }

            let timer = this
                .wait_timer
                .get_or_insert_with(|| Box::pin(Timer::after(PIPE_POLL_INTERVAL)));
            if timer.as_mut().poll(context).is_ready() {
                this.wait_timer = None;
            } else {
                return Poll::Pending;
            }
        }
    }
}

pub(super) struct WindowsPipeWriter {
    handle: Option<OwnedHandle>,
}

impl AsyncWrite for WindowsPipeWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let Some(handle) = self.get_mut().handle.as_ref() else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the child stdin pipe is closed",
            )));
        };
        if buffer.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let requested = buffer.len().min(Dword::MAX as usize) as Dword;
        let mut written = 0;
        if unsafe {
            WriteFile(
                handle.as_raw_handle() as Handle,
                buffer.as_ptr().cast(),
                requested,
                &mut written,
                null_mut(),
            )
        } == FALSE
        {
            Poll::Ready(Err(io::Error::last_os_error()))
        } else {
            Poll::Ready(Ok(written as usize))
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().handle.take();
        Poll::Ready(Ok(()))
    }
}

pub(super) struct SpawnedProcess {
    pub(super) child: WindowsChild,
    pub(super) stdin: Option<WindowsPipeWriter>,
    pub(super) stdout: WindowsPipeReader,
    pub(super) stderr: WindowsPipeReader,
}

/// Starts a process with its job assignment and exact inherited-handle set in
/// place before its first instruction can run.
pub(super) fn spawn(
    program: &str,
    args: &[String],
    stdin: ProcessStdin,
) -> io::Result<SpawnedProcess> {
    if program.contains('\0') || args.iter().any(|argument| argument.contains('\0')) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows process arguments cannot contain a NUL character",
        ));
    }
    let job = create_kill_on_close_job()?;
    let (child_stdin, parent_stdin) = create_stdin(stdin)?;
    let (parent_stdout, child_stdout) = create_pipe(true)?;
    let (parent_stderr, child_stderr) = create_pipe(true)?;
    let inherited_handles = [
        child_stdin.as_raw_handle() as Handle,
        child_stdout.as_raw_handle() as Handle,
        child_stderr.as_raw_handle() as Handle,
    ];
    let job_handle = job.as_raw_handle() as Handle;
    let attributes = AttributeList::new(&job_handle, &inherited_handles)?;
    let mut startup: StartupInfoExW = unsafe { zeroed() };
    startup.startup_info.cb = size_of::<StartupInfoExW>() as Dword;
    startup.startup_info.flags = STARTF_USESTDHANDLES;
    startup.startup_info.std_input = inherited_handles[0];
    startup.startup_info.std_output = inherited_handles[1];
    startup.startup_info.std_error = inherited_handles[2];
    startup.attribute_list = attributes.as_ptr();

    let mut command_line = encode_command_line(program, args);
    let mut process_info: ProcessInformation = unsafe { zeroed() };
    let created = unsafe {
        CreateProcessW(
            null(),
            command_line.as_mut_ptr(),
            null_mut(),
            null_mut(),
            TRUE,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NEW_PROCESS_GROUP,
            null(),
            null(),
            &mut startup.startup_info,
            &mut process_info,
        )
    };
    if created == FALSE {
        return Err(io::Error::last_os_error());
    }

    // CreateProcessW returned both handles on success. The thread handle is no
    // longer needed; the process handle remains waitable for the supervisor.
    let process_handle = unsafe { OwnedHandle::from_raw_handle(process_info.process as RawHandle) };
    let thread_handle = unsafe { OwnedHandle::from_raw_handle(process_info.thread as RawHandle) };
    drop(thread_handle);
    drop(child_stdin);
    drop(child_stdout);
    drop(child_stderr);

    let process = Waitable::new(process_handle).map_err(|error| {
        let _ = unsafe { TerminateJobObject(job.as_raw_handle() as Handle, 1) };
        let deadline = std::time::Instant::now() + super::CLEANUP_TIMEOUT;
        let cleanup = loop {
            match job_is_empty(&job) {
                Ok(true) => break super::ProcessCleanup::Confirmed,
                Ok(false) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(PIPE_POLL_INTERVAL);
                }
                _ => break super::ProcessCleanup::Uncertain,
            }
        };
        io::Error::other(super::SupervisionSetupFailure(cleanup, error))
    })?;
    Ok(SpawnedProcess {
        child: WindowsChild { job, process },
        stdin: parent_stdin,
        stdout: WindowsPipeReader {
            handle: Some(parent_stdout),
            wait_timer: None,
        },
        stderr: WindowsPipeReader {
            handle: Some(parent_stderr),
            wait_timer: None,
        },
    })
}

fn create_kill_on_close_job() -> io::Result<OwnedHandle> {
    let raw_job = unsafe { CreateJobObjectW(null_mut(), null()) };
    let job = own_handle(raw_job)?;
    let mut information: JobObjectExtendedLimitInformation = unsafe { zeroed() };
    information.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle() as Handle,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            (&information as *const JobObjectExtendedLimitInformation).cast(),
            size_of::<JobObjectExtendedLimitInformation>() as Dword,
        )
    } == FALSE
    {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

fn create_stdin(stdin: ProcessStdin) -> io::Result<(OwnedHandle, Option<WindowsPipeWriter>)> {
    match stdin {
        ProcessStdin::Null => {
            let mut name: Vec<u16> = std::ffi::OsStr::new("NUL").encode_wide().collect();
            name.push(0);
            let mut security = inheritable_security_attributes();
            let raw = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ,
                    0x0000_0001 | 0x0000_0002,
                    (&mut security as *mut SecurityAttributes)
                        .cast_const()
                        .cast(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    null_mut(),
                )
            };
            Ok((own_handle(raw)?, None))
        }
        ProcessStdin::Piped => {
            let (child_read, parent_write) = create_pipe(false)?;
            Ok((
                child_read,
                Some(WindowsPipeWriter {
                    handle: Some(parent_write),
                }),
            ))
        }
        ProcessStdin::File(file) => {
            let mut duplicate = null_mut();
            if unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    file.as_raw_handle() as Handle,
                    GetCurrentProcess(),
                    &mut duplicate,
                    0,
                    TRUE,
                    DUPLICATE_SAME_ACCESS,
                )
            } == FALSE
            {
                return Err(io::Error::last_os_error());
            }
            Ok((own_handle(duplicate)?, None))
        }
    }
}

fn create_pipe(parent_reads: bool) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut security = inheritable_security_attributes();
    let mut read_pipe = null_mut();
    let mut write_pipe = null_mut();
    if unsafe { CreatePipe(&mut read_pipe, &mut write_pipe, &mut security, 0) } == FALSE {
        close_if_valid(read_pipe);
        close_if_valid(write_pipe);
        return Err(io::Error::last_os_error());
    }
    let read_pipe = own_handle(read_pipe)?;
    let write_pipe = own_handle(write_pipe)?;
    // Only the parent-owned endpoint is excluded; the child endpoint stays inheritable.
    let parent_handle = if parent_reads {
        read_pipe.as_raw_handle() as Handle
    } else {
        write_pipe.as_raw_handle() as Handle
    };
    if unsafe { SetHandleInformation(parent_handle, HANDLE_FLAG_INHERIT, 0) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok((read_pipe, write_pipe))
}

fn inheritable_security_attributes() -> SecurityAttributes {
    SecurityAttributes {
        length: size_of::<SecurityAttributes>() as Dword,
        security_descriptor: null_mut(),
        inherit_handle: TRUE,
    }
}

fn own_handle(raw: Handle) -> io::Result<OwnedHandle> {
    if raw.is_null() || raw as isize == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(raw as RawHandle) })
    }
}

fn close_if_valid(raw: Handle) {
    if !raw.is_null() && raw as isize != -1 {
        unsafe {
            CloseHandle(raw);
        }
    }
}

fn get_exit_status(process: Handle) -> io::Result<ExitStatus> {
    let mut exit_code = 0;
    if unsafe { GetExitCodeProcess(process, &mut exit_code) } == FALSE {
        Err(io::Error::last_os_error())
    } else {
        Ok(ExitStatus::from_raw(exit_code))
    }
}

struct AttributeList {
    storage: Vec<usize>,
    pointer: *mut c_void,
}

impl AttributeList {
    fn new(job: &Handle, handles: &[Handle]) -> io::Result<Self> {
        let mut required_size = 0;
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut required_size);
        }
        if required_size == 0 {
            return Err(io::Error::last_os_error());
        }
        let word_count = required_size.div_ceil(size_of::<usize>());
        let mut storage = vec![0usize; word_count];
        let pointer = storage.as_mut_ptr().cast::<c_void>();
        if unsafe { InitializeProcThreadAttributeList(pointer, 2, 0, &mut required_size) } == FALSE
        {
            return Err(io::Error::last_os_error());
        }
        let list = Self { storage, pointer };
        list.update(
            PROC_THREAD_ATTRIBUTE_JOB_LIST,
            (job as *const Handle).cast_mut().cast(),
            size_of::<Handle>(),
        )?;
        list.update(
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            handles.as_ptr().cast_mut().cast(),
            std::mem::size_of_val(handles),
        )?;
        Ok(list)
    }

    fn as_ptr(&self) -> *mut c_void {
        let _keep_storage_alive = &self.storage;
        self.pointer
    }

    fn update(&self, attribute: usize, value: *mut c_void, size: usize) -> io::Result<()> {
        if unsafe {
            UpdateProcThreadAttribute(
                self.pointer,
                0,
                attribute,
                value,
                size,
                null_mut(),
                null_mut(),
            )
        } == FALSE
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.pointer);
        }
    }
}

fn encode_command_line(program: &str, args: &[String]) -> Vec<u16> {
    let mut command_line = Vec::new();
    append_quoted_argument(&mut command_line, std::ffi::OsStr::new(program));
    for argument in args {
        command_line.push(b' ' as u16);
        append_quoted_argument(&mut command_line, std::ffi::OsStr::new(argument));
    }
    command_line.push(0);
    command_line
}

fn append_quoted_argument(command_line: &mut Vec<u16>, argument: &std::ffi::OsStr) {
    command_line.push(b'"' as u16);
    let mut backslashes = 0usize;
    for unit in argument.encode_wide() {
        if unit == b'\\' as u16 {
            backslashes += 1;
        } else if unit == b'"' as u16 {
            command_line.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2 + 1));
            command_line.push(unit);
            backslashes = 0;
        } else {
            command_line.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
            command_line.push(unit);
            backslashes = 0;
        }
    }
    command_line.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2));
    command_line.push(b'"' as u16);
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_lite::io::AsyncBufReadExt;
    use std::io::{Read, Write};

    const HELPER_TEST_PREFIX: &str = "owned_process::windows_process::tests::";

    fn helper_args(name: &str) -> Vec<String> {
        vec![
            "--exact".to_string(),
            format!("{HELPER_TEST_PREFIX}{name}"),
            "--ignored".to_string(),
            "--nocapture".to_string(),
        ]
    }

    #[test]
    fn creation_assigns_the_job_and_inherits_only_listed_standard_handles() {
        let mut event_security = inheritable_security_attributes();
        let event_name = format!("Local\\EmuChefOwnedProcessTest-{}", std::process::id());
        let wide_name = event_name.encode_utf16().chain([0]).collect::<Vec<_>>();
        let event = own_handle(unsafe {
            CreateEventW(&mut event_security, FALSE, FALSE, wide_name.as_ptr())
        })
        .expect("an inheritable marker event should be created");
        let marker_handle = event.as_raw_handle() as usize;
        let mut input = tempfile::NamedTempFile::new().expect("stdin fixture should be created");
        writeln!(input, "{marker_handle}\n{event_name}")
            .expect("stdin fixture should contain the marker handle and name");
        input.flush().expect("stdin fixture should be flushed");

        let output = crate::owned_process::run_owned_process_with_stdin_file(
            &std::env::current_exe()
                .expect("test executable should be available")
                .to_string_lossy(),
            &helper_args("job_and_handle_inheritance_helper"),
            crate::owned_process::ProcessOperation::Probe,
            std::fs::File::open(input.path()).expect("stdin fixture should reopen"),
        )
        .expect("the native process should run under the owned job");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let diagnostics = format!(
            "child status: {:?}\nchild stdout:\n{stdout}\nchild stderr:\n{stderr}",
            output.status_code
        );
        assert_eq!(output.status_code, Some(0), "{diagnostics}");
        assert!(stdout.contains("job_member=true"), "{diagnostics}");
        assert!(
            stdout.contains("unrelated_handle_inherited=false"),
            "{diagnostics}"
        );
    }

    #[test]
    fn marker_event_comparison_distinguishes_object_identity_from_slot_reuse() -> io::Result<()> {
        let new_event = || own_handle(unsafe { CreateEventW(null_mut(), FALSE, FALSE, null()) });
        let reopened = new_event()?;
        let same_event = duplicate_handle(reopened.as_raw_handle() as Handle)?;
        let other_event = new_event()?;

        assert!(child_had_marker_event(
            same_event.as_raw_handle() as Handle,
            &reopened
        )?);
        assert!(!child_had_marker_event(
            other_event.as_raw_handle() as Handle,
            &reopened
        )?);
        assert!(!child_had_marker_event(null_mut(), &reopened)?);
        assert!(!child_had_marker_event(
            reopened.as_raw_handle() as Handle,
            &reopened
        )?);
        Ok(())
    }

    #[test]
    fn closing_the_owner_job_terminates_its_local_process_tree() {
        let executable = std::env::current_exe().expect("test executable should be available");
        let mut parts = spawn(
            &executable.to_string_lossy(),
            &helper_args("owner_loss_helper"),
            ProcessStdin::Null,
        )
        .expect("the native helper should start");
        let primary_process = duplicate_handle(parts.child.process.as_raw_handle() as Handle)
            .expect("the primary process wait handle should duplicate");
        let mut reader = futures_lite::io::BufReader::new(&mut parts.stdout);
        let read = async_io::block_on(futures_lite::future::race(
            async {
                loop {
                    let mut line = Vec::new();
                    if reader.read_until(b'\n', &mut line).await? == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the owner helper closed stdout before reporting its child",
                        ));
                    }
                    let line = String::from_utf8_lossy(&line);
                    if let Some(identifier) = line.trim().strip_prefix("descendant_pid=") {
                        return identifier
                            .parse::<Dword>()
                            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
                    }
                }
            },
            async {
                Timer::after(Duration::from_secs(5)).await;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the owner helper did not report its child in time",
                ))
            },
        ))
        .expect("the helper should report its descendant before the deadline");
        let descendant_id = read;
        let descendant = open_process_for_wait(descendant_id)
            .expect("the descendant process wait handle should open");

        drop(reader);
        drop(parts);

        assert!(
            wait_for_exit(&primary_process),
            "the owned process should exit"
        );
        assert!(
            wait_for_exit(&descendant),
            "the owned descendant should exit"
        );
    }

    #[test]
    fn captures_both_output_pipes_while_the_child_writes_past_pipe_capacity() {
        let payload = vec![b'o'; 128 * 1024];
        let output = crate::owned_process::run_owned_process(
            &std::env::current_exe()
                .expect("test executable should be available")
                .to_string_lossy(),
            &helper_args("dual_stream_output_helper"),
            crate::owned_process::ProcessOperation::Probe,
        )
        .expect("both output streams should be drained concurrently");
        assert!(output
            .stdout
            .windows(payload.len())
            .any(|window| window == payload));
        assert!(output
            .stderr
            .windows(payload.len())
            .any(|window| window == payload));
    }

    #[test]
    #[ignore]
    fn job_and_handle_inheritance_helper() {
        let mut marker = String::new();
        std::io::stdin()
            .read_to_string(&mut marker)
            .expect("the marker handle should arrive on stdin");
        let mut input = marker.lines();
        let marker = input
            .next()
            .expect("the marker handle should arrive on stdin")
            .parse::<usize>()
            .expect("the marker handle should be numeric") as Handle;
        let event_name = input.next().expect("the marker needs an event name");
        let mut in_job = FALSE;
        assert_ne!(
            unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut in_job) },
            FALSE,
            "the child should belong to the job at its first instruction"
        );
        let wide_name = event_name.encode_utf16().chain([0]).collect::<Vec<_>>();
        let expected = own_handle(unsafe { OpenEventW(SYNCHRONIZE, FALSE, wide_name.as_ptr()) })
            .expect("the parent marker event should be available by name");
        let marker_inherited = child_had_marker_event(marker, &expected)
            .expect("the child marker slot should be comparable to the named event");
        println!(
            "job_member={}; unrelated_handle_inherited={marker_inherited}",
            in_job != FALSE
        );
    }

    #[test]
    #[ignore]
    fn owner_loss_helper() {
        let executable = std::env::current_exe().expect("test executable should be available");
        let descendant = std::process::Command::new(executable)
            .args(helper_args("descendant_sleep_helper"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("the descendant should start in the inherited job");
        println!("descendant_pid={}", descendant.id());
        std::io::stdout()
            .flush()
            .expect("the descendant identifier should be visible immediately");
        // The test kills this process; Windows then closes its job and ends the descendant.
        std::mem::forget(descendant);
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    #[test]
    #[ignore]
    fn descendant_sleep_helper() {
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    #[test]
    #[ignore]
    fn dual_stream_output_helper() {
        let payload = vec![b'o'; 128 * 1024];
        std::io::stdout()
            .write_all(&payload)
            .expect("stdout payload should write");
        std::io::stderr()
            .write_all(&payload)
            .expect("stderr payload should write");
        std::io::stdout().flush().expect("stdout should flush");
        std::io::stderr().flush().expect("stderr should flush");
    }
}

#[cfg(test)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(
        event_attributes: *mut SecurityAttributes,
        manual_reset: Bool,
        initial_state: Bool,
        name: *const u16,
    ) -> Handle;
    fn OpenEventW(access: Dword, inherit_handle: Bool, name: *const u16) -> Handle;
    fn IsProcessInJob(process: Handle, job: Handle, result: *mut Bool) -> Bool;
    fn OpenProcess(access: Dword, inherit_handle: Bool, process_id: Dword) -> Handle;
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn GetProcAddress(
        module: Handle,
        name: *const std::ffi::c_char,
    ) -> Option<unsafe extern "system" fn() -> isize>;
}

#[cfg(test)]
fn child_had_marker_event(marker: Handle, reopened: &OwnedHandle) -> io::Result<bool> {
    let reference = reopened.as_raw_handle() as Handle;
    // If OpenEventW just allocated the parent's slot number, that slot was free.
    // Any other occupant may be a handle type the child cannot duplicate.
    if marker == reference {
        return Ok(false);
    }
    let name = "KernelBase.dll"
        .encode_utf16()
        .chain([0])
        .collect::<Vec<_>>();
    let module = unsafe { GetModuleHandleW(name.as_ptr()) };
    assert!(!module.is_null(), "KernelBase should be loaded by Windows");
    let function = unsafe { GetProcAddress(module, c"CompareObjectHandles".as_ptr()) }
        .expect("object identity comparison requires Windows 10 or Server 2016");
    // GetProcAddress returns a generic pointer. Use the documented signature.
    let compare: unsafe extern "system" fn(Handle, Handle) -> Bool =
        unsafe { std::mem::transmute(function) };
    if unsafe { compare(marker, reference) } != FALSE {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(ERROR_INVALID_HANDLE) | Some(ERROR_NOT_SAME_OBJECT) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(test)]
const SYNCHRONIZE: Dword = 0x0010_0000;
#[cfg(test)]
const ERROR_INVALID_HANDLE: i32 = 6;
#[cfg(test)]
const ERROR_NOT_SAME_OBJECT: i32 = 1656;

#[cfg(test)]
fn duplicate_handle(source: Handle) -> io::Result<OwnedHandle> {
    let mut duplicate = null_mut();
    if unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            source,
            GetCurrentProcess(),
            &mut duplicate,
            0,
            FALSE,
            DUPLICATE_SAME_ACCESS,
        )
    } == FALSE
    {
        Err(io::Error::last_os_error())
    } else {
        own_handle(duplicate)
    }
}

#[cfg(test)]
fn open_process_for_wait(process_id: Dword) -> io::Result<OwnedHandle> {
    own_handle(unsafe { OpenProcess(SYNCHRONIZE, FALSE, process_id) })
}

#[cfg(test)]
fn wait_for_exit(process: &OwnedHandle) -> bool {
    unsafe { WaitForSingleObject(process.as_raw_handle() as Handle, 5_000) == WAIT_OBJECT_0 }
}
