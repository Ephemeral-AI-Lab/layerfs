//! A private NTFS directory holding two current-user Windows credentials.
//! An unverified file never supplies a control endpoint or a capability.
use crate::{disk, json, names::is_workspace_id, reply::outcome::refused, secret::wipe};
use layerfs_os::{
    windows_credential,
    windows_store::{Directory, Record},
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, SdkRefusal>;

fn invalid() -> SdkRefusal {
    refused(
        "InvalidInput",
        "expected the native host Workspace id returned by mount",
    )
}

fn unavailable() -> SdkRefusal {
    refused(
        "Unavailable",
        "cannot verify the private Windows controller record for this user and Home",
    )
}

fn private(error: io::Error) -> SdkRefusal {
    if error.kind() == io::ErrorKind::NotFound {
        refused(
            "NotFound",
            "no local Windows controller record for this Workspace",
        )
    } else {
        unavailable()
    }
}

/// Pinned controller records for one Windows Home and Workspace.
pub struct ControllerRecords {
    path: PathBuf,
    scope: String,
    _pin: Directory,
}

impl ControllerRecords {
    /// Create a new owner before launch. Never adopt an existing directory.
    pub fn create(home: &Path, id: &str) -> Result<Self> {
        Self::at(home, id, true)
    }

    /// Locate a previously recorded owner without creating any directories.
    pub fn open(home: &Path, id: &str) -> Result<Self> {
        Self::at(home, id, false)
    }

    /// The dedicated sibling directory owned by this launch.
    pub fn runtime(&self) -> PathBuf {
        self.path.join("runtime")
    }

    /// Record the private controller before Bind.
    pub fn save_client(&self, client: &SdkValue) -> Result<()> {
        self.save(CLIENT, client)
    }

    /// Record the one successful offer.
    pub fn save_binding(&self, binding: &SdkValue) -> Result<()> {
        self.save(BINDING, binding)
    }

    /// Read the client credential and exact binding from distinct sealed records.
    pub fn load(&self) -> Result<SdkValue> {
        let binding = self.read(BINDING)?;
        let namespace = binding.get("namespace").cloned().ok_or_else(unavailable)?;
        let mount = binding.get("mount").cloned().ok_or_else(unavailable)?;
        let value = disk::with_field(self.read(CLIENT)?, "namespace", namespace);
        Ok(disk::with_field(value, "mount", mount))
    }

    fn at(home: &Path, id: &str, create: bool) -> Result<Self> {
        if !is_workspace_id(id) {
            return Err(invalid());
        }
        let root = home.parent().ok_or_else(unavailable)?;
        let _root = Directory::check(root).map_err(private)?;
        let _home = Directory::check(home).map_err(private)?;
        let file = disk::opened(home)?;
        if disk::root::home_in(root) != home || file.layout != disk::LAYOUT_VERSION {
            return Err(unavailable());
        }
        let parent = root.join("windows-nfs");
        if create {
            match fs::create_dir(&parent) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(_) => return Err(unavailable()),
            }
        }
        let _parent = Directory::check(&parent).map_err(private)?;
        let path = parent.join(id);
        let pin = if create {
            Directory::create(&path)
        } else {
            Directory::check(&path)
        }
        .map_err(private)?;
        let scope = format!("{}\0{id}\0", file.id);
        Ok(Self {
            path,
            scope,
            _pin: pin,
        })
    }

    fn save(&self, name: &str, data: &SdkValue) -> Result<()> {
        let path = self.path.join(name);
        let scope = format!("{}{name}", self.scope);
        let bytes = windows_credential::seal(json::print(data).into_bytes(), scope.as_bytes())
            .map_err(|_| unavailable())?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .custom_flags(0x0020_0000)
            .open(&path)
            .map_err(|_| unavailable())?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| unavailable())?;
        drop(file);
        let _held = Record::pin(&path).map_err(|_| unavailable())?;
        if fs::read(&path).map_err(|_| unavailable())? != bytes {
            return Err(unavailable());
        }
        Ok(())
    }

    fn read(&self, name: &str) -> Result<SdkValue> {
        let path = self.path.join(name);
        let _held = Record::pin(&path).map_err(private)?;
        // Only fixed identifiers and control keys go in these records.
        // Reject a substituted data file before allocating a buffer for it.
        if fs::metadata(&path).map_err(private)?.len() > 64 * 1024 {
            return Err(unavailable());
        }
        let scope = format!("{}{name}", self.scope);
        let data = windows_credential::open(fs::read(&path).map_err(private)?, scope.as_bytes())
            .map_err(|_| unavailable())?;
        let value = std::str::from_utf8(&data)
            .ok()
            .and_then(|text| json::parse(text).ok());
        wipe::bytes(data);
        value.ok_or_else(unavailable)
    }
}

const CLIENT: &str = "client.dpapi";
const BINDING: &str = "binding.dpapi";
