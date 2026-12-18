//! Minimal VSS requestor: one non-persistent, backup-context snapshot of one volume.
//!
//! `IVssBackupComponents` is a C++ interface with no COM type metadata, so the
//! `windows` crate cannot generate it. We call it through its vtable directly;
//! slot numbers follow `vsbackup.h` (IUnknown takes slots 0 to 2).

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::c_void;
use std::ptr::null_mut;
use windows::Win32::Foundation::{E_ACCESSDENIED, RPC_E_TOO_LATE};
use windows::Win32::Storage::Vss::{
    IVssAsync, VSS_BACKUP_TYPE, VSS_BT_COPY, VSS_CTX_BACKUP, VSS_OBJECT_SNAPSHOT_SET,
    VSS_OBJECT_TYPE, VSS_S_ASYNC_FINISHED, VSS_SNAPSHOT_PROP,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoInitializeSecurity, EOAC_DYNAMIC_CLOAKING,
    RPC_C_AUTHN_LEVEL_PKT_PRIVACY, RPC_C_IMP_LEVEL_IDENTIFY,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{BOOL, GUID, HRESULT, IUnknown, Interface, s, w};

use super::{from_wide_ptr, wide};

// vtable slots of IVssBackupComponents (vsbackup.h)
const INITIALIZE_FOR_BACKUP: usize = 5;
const SET_BACKUP_STATE: usize = 6;
const GATHER_WRITER_METADATA: usize = 9;
const FREE_WRITER_METADATA: usize = 12;
const PREPARE_FOR_BACKUP: usize = 14;
const ABORT_BACKUP: usize = 15;
const BACKUP_COMPLETE: usize = 27;
const SET_CONTEXT: usize = 35;
const START_SNAPSHOT_SET: usize = 36;
const ADD_TO_SNAPSHOT_SET: usize = 37;
const DO_SNAPSHOT_SET: usize = 38;
const DELETE_SNAPSHOTS: usize = 39;
const GET_SNAPSHOT_PROPERTIES: usize = 42;

type FnAsync = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
type FnVoid = unsafe extern "system" fn(*mut c_void) -> HRESULT;
type FnInitBackup = unsafe extern "system" fn(*mut c_void, *mut u16) -> HRESULT;
type FnSetBackupState =
    unsafe extern "system" fn(*mut c_void, bool, bool, VSS_BACKUP_TYPE, bool) -> HRESULT;
type FnSetContext = unsafe extern "system" fn(*mut c_void, i32) -> HRESULT;
type FnStartSet = unsafe extern "system" fn(*mut c_void, *mut GUID) -> HRESULT;
type FnAddToSet = unsafe extern "system" fn(*mut c_void, *const u16, GUID, *mut GUID) -> HRESULT;
type FnDelete = unsafe extern "system" fn(
    *mut c_void,
    GUID,
    VSS_OBJECT_TYPE,
    BOOL,
    *mut i32,
    *mut GUID,
) -> HRESULT;
type FnGetProps = unsafe extern "system" fn(*mut c_void, GUID, *mut VSS_SNAPSHOT_PROP) -> HRESULT;
type FnCreate = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type FnFreeProps = unsafe extern "system" fn(*mut VSS_SNAPSHOT_PROP);

/// Owned `IVssBackupComponents*`. Releasing it deletes a backup-context snapshot.
struct Components(IUnknown);

impl Components {
    fn raw(&self) -> *mut c_void {
        self.0.as_raw()
    }

    /// Fetches vtable slot `idx` as a function pointer of type `F`.
    unsafe fn slot<F: Copy>(&self, idx: usize) -> F {
        unsafe {
            let vtbl = *(self.raw() as *const *const usize);
            std::mem::transmute_copy::<usize, F>(&*vtbl.add(idx))
        }
    }

    fn call_async(&self, idx: usize, what: &str) -> Result<()> {
        let mut a: *mut c_void = null_mut();
        let f: FnAsync = unsafe { self.slot(idx) };
        unsafe { f(self.raw(), &mut a) }
            .ok()
            .with_context(|| what.to_string())?;
        wait(a).with_context(|| what.to_string())
    }
}

/// Waits for an `IVssAsync` and turns its final status into a Result.
fn wait(raw: *mut c_void) -> Result<()> {
    if raw.is_null() {
        bail!("VSS returned no async object");
    }
    let a = unsafe { IVssAsync::from_raw(raw) };
    unsafe { a.Wait(u32::MAX) }?;
    let mut hr = HRESULT(0);
    unsafe { a.QueryStatus(&mut hr, null_mut()) }?;
    if hr == VSS_S_ASYNC_FINISHED {
        Ok(())
    } else {
        Err(anyhow!(
            "VSS async operation ended with 0x{:08x}",
            hr.0 as u32
        ))
    }
}

fn init_com() -> Result<()> {
    unsafe {
        // S_FALSE (already initialised on this thread) is fine.
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .context("CoInitializeEx")?;
        if let Err(e) = CoInitializeSecurity(
            None,
            -1,
            None,
            None,
            RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
            RPC_C_IMP_LEVEL_IDENTIFY,
            None,
            EOAC_DYNAMIC_CLOAKING,
            None,
        ) && e.code() != RPC_E_TOO_LATE
        {
            return Err(e).context("CoInitializeSecurity");
        }
    }
    Ok(())
}

pub struct Snapshot {
    comps: Components,
    set_id: GUID,
    /// One shadow device per volume, in the order given:
    /// `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN`
    pub devices: Vec<String>,
    completed: bool,
}

impl Snapshot {
    /// Snapshots `volume` (a `\\?\Volume{guid}\` path). Writers are asked to
    /// flush, so the result is application-consistent. Uses a COPY backup so other
    /// backup tools' log truncation and differential bases are left alone.
    pub fn create(volume: &str) -> Result<Snapshot> {
        Self::create_set(&[volume])
    }

    /// Snapshots several volumes at the same instant (one snapshot set), so a
    /// whole disk is captured consistently.
    pub fn create_set(volumes: &[&str]) -> Result<Snapshot> {
        init_com()?;

        let dll = unsafe { LoadLibraryW(w!("vssapi.dll")) }.context("loading vssapi.dll")?;
        let create = unsafe {
            GetProcAddress(
                dll,
                s!("?CreateVssBackupComponents@@YAJPEAPEAVIVssBackupComponents@@@Z"),
            )
        }
        .ok_or_else(|| anyhow!("CreateVssBackupComponents not found in vssapi.dll"))?;
        let create: FnCreate = unsafe { std::mem::transmute(create) };
        let free_props: Option<FnFreeProps> =
            unsafe { GetProcAddress(dll, s!("VssFreeSnapshotProperties")) }
                .map(|p| unsafe { std::mem::transmute::<_, FnFreeProps>(p) });

        let mut raw: *mut c_void = null_mut();
        let hr = unsafe { create(&mut raw) };
        if hr == E_ACCESSDENIED {
            bail!("VSS refused access: run this from an elevated (Administrator) terminal");
        }
        hr.ok().context("CreateVssBackupComponents")?;
        let comps = Components(unsafe { IUnknown::from_raw(raw) });

        let snap = (|| -> Result<(GUID, Vec<GUID>)> {
            unsafe {
                let f: FnInitBackup = comps.slot(INITIALIZE_FOR_BACKUP);
                f(comps.raw(), null_mut())
                    .ok()
                    .context("InitializeForBackup")?;
                let f: FnSetContext = comps.slot(SET_CONTEXT);
                f(comps.raw(), VSS_CTX_BACKUP.0)
                    .ok()
                    .context("SetContext")?;
                let f: FnSetBackupState = comps.slot(SET_BACKUP_STATE);
                f(comps.raw(), false, true, VSS_BT_COPY, false)
                    .ok()
                    .context("SetBackupState")?;
            }
            comps.call_async(GATHER_WRITER_METADATA, "GatherWriterMetadata")?;
            unsafe {
                let f: FnVoid = comps.slot(FREE_WRITER_METADATA);
                let _ = f(comps.raw());
            }

            let mut set_id = GUID::zeroed();
            let mut snap_ids = Vec::new();
            unsafe {
                let f: FnStartSet = comps.slot(START_SNAPSHOT_SET);
                f(comps.raw(), &mut set_id)
                    .ok()
                    .context("StartSnapshotSet")?;
            }
            for volume in volumes {
                let vol = wide(volume);
                let mut snap_id = GUID::zeroed();
                unsafe {
                    let f: FnAddToSet = comps.slot(ADD_TO_SNAPSHOT_SET);
                    f(comps.raw(), vol.as_ptr(), GUID::zeroed(), &mut snap_id)
                        .ok()
                        .with_context(|| {
                            format!("AddToSnapshotSet({volume}): is VSS supported on this volume?")
                        })?;
                }
                snap_ids.push(snap_id);
            }
            comps.call_async(PREPARE_FOR_BACKUP, "PrepareForBackup")?;
            comps.call_async(DO_SNAPSHOT_SET, "DoSnapshotSet")?;
            Ok((set_id, snap_ids))
        })();

        let (set_id, snapshot_ids) = match snap {
            Ok(ids) => ids,
            Err(e) => {
                unsafe {
                    let f: FnVoid = comps.slot(ABORT_BACKUP);
                    let _ = f(comps.raw());
                }
                return Err(e);
            }
        };

        // From here on, dropping `me` deletes the snapshot set if anything fails.
        let mut me = Snapshot {
            comps,
            set_id,
            devices: Vec::new(),
            completed: false,
        };
        for id in snapshot_ids {
            let mut props = VSS_SNAPSHOT_PROP::default();
            unsafe {
                let f: FnGetProps = me.comps.slot(GET_SNAPSHOT_PROPERTIES);
                f(me.comps.raw(), id, &mut props)
                    .ok()
                    .context("GetSnapshotProperties")?;
            }
            me.devices
                .push(unsafe { from_wide_ptr(props.m_pwszSnapshotDeviceObject) });
            if let Some(free) = free_props {
                unsafe { free(&mut props) };
            }
        }
        Ok(me)
    }

    /// Tells writers the backup succeeded. Call after the data has been read.
    pub fn complete(&mut self) -> Result<()> {
        self.comps.call_async(BACKUP_COMPLETE, "BackupComplete")?;
        self.completed = true;
        Ok(())
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        unsafe {
            if !self.completed {
                let f: FnVoid = self.comps.slot(ABORT_BACKUP);
                let _ = f(self.comps.raw());
            }
            // Releasing the components would delete the snapshot too; do it explicitly
            // so a crash between here and Release cannot leave one behind.
            let f: FnDelete = self.comps.slot(DELETE_SNAPSHOTS);
            let mut deleted = 0i32;
            let mut failed = GUID::zeroed();
            let _ = f(
                self.comps.raw(),
                self.set_id,
                VSS_OBJECT_SNAPSHOT_SET,
                BOOL(1),
                &mut deleted,
                &mut failed,
            );
        }
    }
}
