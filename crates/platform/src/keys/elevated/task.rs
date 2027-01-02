//! Per-account, on-demand shortcut helper. Only setup and removal request UAC.
//! The task has a fixed action, no arguments, no triggers and no saved credentials.
use crate::{util, wins};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::time::Duration;
use windows::core::{w, Error, Interface, Result, BSTR, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::*;
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::TaskScheduler::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const HELPER: &str = "SmoothShortcuts.exe";
const INSTALL: &str = "--install-shortcuts";
const REMOVE: &str = "--remove-shortcuts";
const HOST: &str = "host.txt";

struct Location {
    sid: String,
    dir: PathBuf,
}

fn invalid() -> Error {
    Error::from_hresult(E_ACCESSDENIED)
}

fn path(p: &Path) -> Result<&str> {
    p.to_str().ok_or_else(invalid)
}

impl Location {
    fn current() -> Result<Self> {
        // Never use a path supplied by the caller, a user setting or %ProgramFiles%.
        let mut buf = [0u16; 512];
        let mut bytes = size_of_val(&buf) as u32;
        unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion"),
                w!("ProgramFilesDir"),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
            .ok()?;
        }
        let root = PathBuf::from(util::text(&buf));
        let sid = util::own_sid().ok_or_else(invalid)?;
        if !root.is_absolute() || path(&root)?.contains(['%', '$']) {
            return Err(invalid());
        }
        let dir = root.join(format!("Smooth Shortcuts {sid}"));
        Ok(Self { sid, dir })
    }

    fn name(&self) -> BSTR {
        BSTR::from(format!("Smooth Shortcuts - {}", self.sid))
    }

    fn image(&self) -> PathBuf {
        self.dir.join(HELPER)
    }

    fn present(&self) -> bool {
        fs::symlink_metadata(&self.dir).is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
    }

    fn host(&self) -> Result<String> {
        if !self.present() {
            return Err(invalid());
        }
        Ok(fs::read_to_string(self.dir.join(HOST))?)
    }

    // Set the owner on each object explicitly. An owner could otherwise
    // change the permissions even if the DACL only granted read and execute.
    fn protected<T>(&self, create: impl FnOnce(&mut SECURITY_ATTRIBUTES) -> Result<T>) -> Result<T> {
        let sddl = HSTRING::from(format!("O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;{})", self.sid));
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None)?;
            let mut sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, ..Default::default() };
            let created = create(&mut sa);
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            created
        }
    }

    fn create_file(&self, p: &Path) -> Result<fs::File> {
        self.protected(|sa| unsafe {
            let file = CreateFileW(&HSTRING::from(p), GENERIC_WRITE.0, FILE_SHARE_NONE, Some(sa), CREATE_NEW, FILE_ATTRIBUTE_NORMAL, None)?;
            Ok(fs::File::from_raw_handle(file.0))
        })
    }

    fn definition(&self, service: &ITaskService) -> Result<ITaskDefinition> {
        unsafe {
            let definition = service.NewTask(0)?;
            definition.RegistrationInfo()?.SetDescription(&BSTR::from("Routes Win and Alt+Tab over administrator windows while Smooth is open."))?;
            let principal = definition.Principal()?;
            principal.SetUserId(&BSTR::from(self.sid.as_str()))?;
            principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
            principal.SetRunLevel(TASK_RUNLEVEL_HIGHEST)?;
            let settings = definition.Settings()?;
            settings.SetAllowDemandStart(VARIANT_TRUE)?;
            settings.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
            settings.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
            settings.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
            settings.SetMultipleInstances(TASK_INSTANCES_QUEUE)?;
            let action: IExecAction = definition.Actions()?.Create(TASK_ACTION_EXEC)?.cast()?;
            action.SetPath(&BSTR::from(path(&self.image())?))?;
            action.SetWorkingDirectory(&BSTR::from(path(&self.dir)?))?;
            Ok(definition)
        }
    }

    fn register(&self, service: &ITaskService, folder: &ITaskFolder) -> Result<()> {
        let user = self.sid.as_str();
        let acl = format!("O:BAG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGX;;;{user})");
        let definition = self.definition(service)?;
        unsafe {
            folder.RegisterTaskDefinition(
                &self.name(),
                &definition,
                TASK_CREATE.0 | TASK_DONT_ADD_PRINCIPAL_ACE.0,
                &VARIANT::from(user),
                &VARIANT::default(),
                TASK_LOGON_INTERACTIVE_TOKEN,
                &VARIANT::from(acl.as_str()),
            )?;
        }
        Ok(())
    }

    fn checked_task(&self, folder: &ITaskFolder) -> Result<IRegisteredTask> {
        unsafe {
            let task = folder.GetTask(&self.name())?;
            self.validate(&task.Definition()?)?;
            Ok(task)
        }
    }

    fn validate(&self, definition: &ITaskDefinition) -> Result<()> {
        unsafe {
            let actions = definition.Actions()?;
            let (mut count, mut triggers) = (0, 0);
            actions.Count(&mut count)?;
            definition.Triggers()?.Count(&mut triggers)?;
            if count != 1 || triggers != 0 {
                return Err(invalid());
            }
            let action: IExecAction = actions.get_Item(1)?.cast()?;
            let (mut exe, mut args, mut dir) = (BSTR::new(), BSTR::new(), BSTR::new());
            action.Path(&mut exe)?;
            action.Arguments(&mut args)?;
            action.WorkingDirectory(&mut dir)?;
            if !args.is_empty() || path(&self.image())? != exe || path(&self.dir)? != dir {
                return Err(invalid());
            }
            Ok(())
        }
    }

    fn install(&self, service: &ITaskService, folder: &ITaskFolder) -> Result<()> {
        let exe = util::process_path(std::process::id()).ok_or_else(invalid)?;
        let mut source = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).open(&exe)?;
        // Never reuse an existing directory or junction.
        self.protected(|sa| unsafe { CreateDirectoryW(&HSTRING::from(self.dir.as_path()), Some(sa)) })?;
        let result = (|| {
            // Copy bytes, never the source file's permissions.
            let mut dest = self.create_file(&self.image())?;
            io::copy(&mut source, &mut dest)?;
            dest.sync_all()?;
            drop(dest);
            self.create_file(&self.dir.join(HOST))?.write_all(exe.as_bytes())?;
            self.register(service, folder)
        })();
        if result.is_err() {
            let _ = self.remove_files();
        }
        result
    }

    fn remove_files(&self) -> Result<()> {
        // Only our two files, never a recursive removal. Let the old hook exit on its timer.
        for file in [self.image(), self.dir.join(HOST)] {
            for attempt in 0..=20 {
                match fs::remove_file(&file) {
                    Ok(()) => break,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    Err(e) if attempt < 20 && matches!(e.raw_os_error(), Some(5 | 32)) => std::thread::sleep(Duration::from_millis(100)),
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(fs::remove_dir(&self.dir)?)
    }

    fn remove(&self, folder: &ITaskFolder) -> Result<()> {
        if !self.present() {
            return Err(invalid());
        }
        match self.checked_task(folder) {
            Ok(_) => unsafe { folder.DeleteTask(&self.name(), 0)? },
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {} // Retry interrupted cleanup.
            Err(e) => return Err(e),
        }
        self.remove_files()
    }
}

fn scheduler() -> Result<(ITaskService, ITaskFolder)> {
    unsafe {
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let empty = VARIANT::default();
        service.Connect(&empty, &empty, &empty, &empty)?;
        let root = service.GetFolder(&BSTR::from("\\"))?;
        Ok((service, root))
    }
}

pub fn installed() -> bool {
    Location::current().is_ok_and(|l| l.present())
}

pub(super) fn start() -> Result<()> {
    let loc = Location::current()?;
    let me = util::process_path(std::process::id()).ok_or_else(invalid)?;
    if !me.eq_ignore_ascii_case(&loc.host()?) || !loc.image().is_file() {
        return Err(Error::new(E_FAIL, "Remove and reinstall the shortcut helper for this copy of Smooth."));
    }
    let (_, folder) = scheduler()?;
    let task = loc.checked_task(&folder)?;
    unsafe { task.Run(&VARIANT::default())? };
    Ok(())
}

/// This is the only route to an elevation prompt. Called from an explicit
/// settings action or from uninstall, never at sign-in or during startup.
pub fn request(owner: isize, install: bool) -> Result<()> {
    let loc = Location::current()?;
    let exe = util::process_path(std::process::id()).ok_or_else(invalid)?;
    let _pin = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).open(&exe)?;
    let exe = HSTRING::from(exe);
    let verb = if install { INSTALL } else { REMOVE };
    let args = HSTRING::from(format!("{verb} {}", loc.sid));
    unsafe {
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            hwnd: util::hwnd(owner),
            lpVerb: w!("runas"),
            lpFile: PCWSTR(exe.as_ptr()),
            lpParameters: PCWSTR(args.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        ShellExecuteExW(&mut info)?;
        if info.hProcess.is_invalid() {
            return Err(invalid());
        }
        let mut code = 0;
        let done = WaitForSingleObject(info.hProcess, INFINITE) == WAIT_OBJECT_0 && GetExitCodeProcess(info.hProcess, &mut code).is_ok();
        let _ = CloseHandle(info.hProcess);
        if !done {
            return Err(invalid());
        }
        if code != 0 {
            return Err(Error::from_hresult(windows::core::HRESULT(code as i32)));
        }
    }
    Ok(())
}

fn setup(install: bool, sid: &str) -> Result<()> {
    let loc = Location::current()?;
    // Reject over-the-shoulder credentials for a different Windows account.
    if sid != loc.sid || wins::token_elevated(std::process::id()) != Some(true) {
        return Err(invalid());
    }
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let (service, folder) = scheduler()?;
    if install {
        loc.install(&service, &folder)
    } else {
        loc.remove(&folder)
    }
}

fn host_for(loc: &Location) -> Result<HWND> {
    let expected = loc.host()?;
    let mut after = None;
    unsafe {
        while let Ok(h) = FindWindowExW(None, after, w!("SmoothShellHost"), None) {
            after = Some(h);
            let pid = wins::pid(h);
            if super::session(h) == 0 || !util::process_path(pid).is_some_and(|p| p.eq_ignore_ascii_case(&expected)) {
                continue;
            }
            let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
            let user = util::token_sid(proc);
            let _ = CloseHandle(proc);
            if user.as_ref() == Some(&loc.sid) && wins::pid(h) == pid {
                return Ok(h);
            }
        }
    }
    Err(invalid())
}

fn serve() -> Result<()> {
    let loc = Location::current()?;
    let me = util::process_path(std::process::id()).ok_or_else(invalid)?;
    if !me.eq_ignore_ascii_case(path(&loc.image())?) || wins::token_elevated(std::process::id()) != Some(true) {
        return Err(invalid());
    }
    let host = host_for(&loc)?;
    super::run(host, super::session(host));
    Ok(())
}

/// The installed copy cannot dispatch the main shell, open documents or run
/// an arbitrary command. Its only mode has no command-line arguments.
pub fn entry(args: &[String]) -> Option<Result<()>> {
    let image = std::env::current_exe().ok()?;
    let helper = image.file_name()?.eq_ignore_ascii_case(HELPER);
    if helper {
        return Some(if args.is_empty() { serve() } else { Err(invalid()) });
    }
    match args.first()?.as_str() {
        INSTALL | REMOVE => Some(match args {
            [verb, sid] => setup(verb == INSTALL, sid),
            _ => Err(invalid()),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::PWSTR;
    use windows::Win32::Security::{EqualSid, LookupAccountNameW, PSID, SID_NAME_USE};

    fn same_account(user: &BSTR, expected: &str) -> Result<()> {
        // Task Scheduler may return an account name even when given a SID.
        if expected == *user {
            return Ok(());
        }
        let (mut bytes, mut domain) = ([0u64; 16], [0u16; 256]);
        let id = PSID(bytes.as_mut_ptr().cast());
        let (mut size, mut len) = (size_of_val(&bytes) as u32, domain.len() as u32);
        unsafe {
            LookupAccountNameW(None, &HSTRING::from(user.to_string()), Some(id), &mut size, Some(PWSTR(domain.as_mut_ptr())), &mut len, &mut SID_NAME_USE::default())?;
            let mut sid = PSID::default();
            ConvertStringSidToSidW(&HSTRING::from(expected), &mut sid)?;
            let same = EqualSid(id, sid);
            let _ = LocalFree(Some(HLOCAL(sid.0)));
            same
        }
    }

    #[test]
    fn setup_rejects_a_different_account_and_extra_arguments() {
        assert!(entry(&[INSTALL.into(), "wrong".into()]).unwrap().is_err());
        assert!(entry(&[REMOVE.into(), "wrong".into()]).unwrap().is_err());
        assert!(entry(&[INSTALL.into(), String::new(), "extra".into()]).unwrap().is_err());
        assert!(entry(&[REMOVE.into()]).unwrap().is_err());
        assert!(entry(&["--version".into()]).is_none());
        assert!(entry(&[]).is_none());
    }

    #[test]
    fn only_a_fixed_interactive_action_is_accepted() -> Result<()> {
        // Build a definition in memory. No registration, launch, or elevation.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let loc = Location::current()?;
            loc.protected(|sa| {
                assert!(!sa.lpSecurityDescriptor.is_null());
                Ok(())
            })?;
            let (service, _) = scheduler()?;
            let d = loc.definition(&service)?;
            loc.validate(&d)?;
            let principal = d.Principal()?;
            let mut user = BSTR::new();
            let mut logon = TASK_LOGON_TYPE::default();
            let mut level = TASK_RUNLEVEL_TYPE::default();
            principal.UserId(&mut user)?;
            principal.LogonType(&mut logon)?;
            principal.RunLevel(&mut level)?;
            same_account(&user, &loc.sid)?;
            assert_eq!(logon, TASK_LOGON_INTERACTIVE_TOKEN);
            assert_eq!(level, TASK_RUNLEVEL_HIGHEST);
            let settings = d.Settings()?;
            let mut value = VARIANT_FALSE;
            settings.AllowDemandStart(&mut value)?;
            assert_eq!(value, VARIANT_TRUE);
            settings.DisallowStartIfOnBatteries(&mut value)?;
            assert_eq!(value, VARIANT_FALSE);
            settings.StopIfGoingOnBatteries(&mut value)?;
            assert_eq!(value, VARIANT_FALSE);
            let mut limit = BSTR::new();
            settings.ExecutionTimeLimit(&mut limit)?;
            assert_eq!("PT0S", limit);
            let action: IExecAction = d.Actions()?.get_Item(1)?.cast()?;
            action.SetArguments(&BSTR::from("extra"))?;
            assert!(loc.validate(&d).is_err());
            action.SetArguments(&BSTR::new())?;
            action.SetPath(&BSTR::from("other.exe"))?;
            assert!(loc.validate(&d).is_err());
            let d = loc.definition(&service)?;
            d.Actions()?.Create(TASK_ACTION_EXEC)?;
            assert!(loc.validate(&d).is_err());
            let d = loc.definition(&service)?;
            d.Triggers()?.Create(TASK_TRIGGER_LOGON)?;
            assert!(loc.validate(&d).is_err());
        }
        Ok(())
    }
}
