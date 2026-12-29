//! Windows-only acceptance example using the public Rust entry points.
//! Supply an existing private NTFS parent and two unused 127.0.x.y
//! addresses. A new 'review' directory belongs to this one run. Do not
//! reuse it on any outcome. See docs/architecture/api/sdk/windows-nfs.md.
#![forbid(unsafe_code)]

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("This example requires Windows Client for NFS.");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    match review::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(stage) => {
            eprintln!(
                "CHECK stopped at {stage}. Keep the private runtime and all records. No replay."
            );
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
mod review {
    use layerfs_api::{call, home::with_field, json, WindowsNfsSession};
    use layerfs_protocol::sdk::SdkValue as V;
    use std::{
        fs,
        io::Write,
        net::Ipv4Addr,
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };
    type Result<T> = std::result::Result<T, String>;
    const FILE: &str = "receipt.txt";
    const PROJECT: &str = "store/windows";

    fn require(ok: bool, stage: &str) -> Result<()> {
        if ok {
            Ok(())
        } else {
            Err(stage.to_owned())
        }
    }
    fn text<'a>(v: &'a V, key: &str) -> Result<&'a str> {
        v.get_text(key).ok_or_else(|| format!("missing {key}"))
    }
    fn local<T>(r: std::io::Result<T>, stage: &str) -> Result<T> {
        r.map_err(|e| format!("{stage} ({:?})", e.raw_os_error()))
    }
    fn request(root: &Path, method: &str, args: V) -> Result<V> {
        let args = with_field(args, "caller", V::text("windows-review"));
        let args = with_field(args, "detail", V::Bool(true));
        call(Some(root), method, args, &mut |_| {}).map_err(|e| format!("{method} ({})", e.code))
    }
    fn prepare(root: &Path, source: &Path) -> Result<String> {
        request(root, "home.init", V::map([]))?;
        let store = request(root, "store.create", V::map([("name", V::text("store"))]))?;
        require(
            store.get_text("profile") == Some("normal")
                && store.get_text("engine") == Some("sqlite"),
            "Normal Store",
        )?;
        let init = request(
            root,
            "project.init",
            V::map([
                ("project", V::text(PROJECT)),
                ("folder", V::text(source.to_str().ok_or("source path")?)),
            ]),
        )?;
        let branch = request(
            root,
            "branch.fork",
            V::map([("project", V::text(PROJECT)), ("name", V::text("work"))]),
        )?;
        let original = text(&init, "commit")?;
        require(
            text(&branch, "commit")? == original && original.len() == 66,
            "initial Branch",
        )?;
        println!("CHECK public SDK created Normal Store, project and Branch");
        Ok(original.to_owned())
    }

    struct View<'a> {
        root: &'a Path,
        workspace: String,
        receipt: V,
        mount: PathBuf,
        head: String,
    }
    impl<'a> View<'a> {
        fn open(
            root: &'a Path,
            owner: &WindowsNfsSession,
            address: Ipv4Addr,
            writable: bool,
        ) -> Result<Self> {
            let mut receipt = owner.controller(address).map_err(|e| e.code)?;
            let offer = request(
                root,
                "workspace.mount",
                V::map([
                    ("project", V::text(PROJECT)),
                    ("branch", V::text("work")),
                    ("host", V::Bool(true)),
                    ("writable", V::Bool(writable)),
                    ("controller", V::text(json::print(&receipt))),
                ]),
            )?;
            let workspace = text(&offer, "workspace")?.to_owned();
            let unc = text(&offer, "path")?;
            require(
                text(&offer, "outcome")? == "offered"
                    && offer.get("read_only") == Some(&V::Bool(!writable))
                    && workspace == format!("host:{}", text(&receipt, "workspace")?)
                    && unc.starts_with(&format!("\\\\{address}\\")),
                "mount identity",
            )?;
            for key in ["namespace", "mount"] {
                let v = offer.get(key).ok_or("missing binding")?.clone();
                receipt = with_field(receipt, key, v);
            }
            Ok(Self {
                root,
                workspace,
                receipt,
                mount: unc.into(),
                head: text(&offer, "commit")?.to_owned(),
            })
        }
        fn control(&self, method: &str, input: &V, flags: V) -> Result<V> {
            let args = with_field(flags, "workspace", V::text(&self.workspace));
            request(
                self.root,
                method,
                with_field(args, "controller", V::text(json::print(input))),
            )
        }
        fn status(&self) -> Result<u64> {
            let answer = self.control(
                "workspace.status",
                &self.receipt,
                V::map([("observe_unc", V::Bool(true))]),
            )?;
            require(
                text(&answer, "commit")? == self.head && text(&answer, "activity")? == "Attaching",
                "status",
            )?;
            text(&answer, "umnt_replies")?
                .parse()
                .map_err(|_| "UMNT counter".into())
        }
        fn verify(&self, bytes: &[u8]) -> Result<()> {
            let mut entries = local(fs::read_dir(&self.mount), "enumeration")?;
            let item = local(entries.next().ok_or("empty view")?, "entry")?;
            require(
                item.file_name() == FILE && entries.next().is_none(),
                "exact names",
            )?;
            require(
                local(fs::read(self.mount.join(FILE)), "read")? == bytes,
                "exact bytes",
            )?;
            println!("CHECK Windows enumeration and {} exact bytes", bytes.len());
            Ok(())
        }
        fn publish(&mut self, data: &[u8]) -> Result<()> {
            {
                let mut file = local(fs::File::create_new(self.mount.join(FILE)), "create")?;
                local(file.write_all(data), "write")?;
            }
            self.verify(data)?;
            // This example is the only writer. No open client handle or
            // external process can change the file set during capture.
            let input = with_field(
                self.receipt.clone(),
                "flush_files",
                V::List(vec![V::text(FILE)]),
            );
            let result = self.control("workspace.commit", &input, V::map([]))?;
            let head = text(&result, "commit")?;
            require(
                text(&result, "outcome")? == "committed" && head != self.head && head.len() == 66,
                "live Commit",
            )?;
            self.head = head.to_owned();
            self.status()?;
            println!("CHECK live Commit {head}");
            self.verify(data)
        }

        fn close(self) -> Result<()> {
            // The caller owns every client of this private share. Hold
            // the last known read handle through the first observation.
            let last = local(fs::File::open(self.mount.join(FILE)), "last read handle")?;
            let held = self.status()?;
            drop(last);
            let start = Instant::now();
            let baseline = self.status()?;
            require(baseline >= held, "UMNT ordering")?;
            let limit = Duration::from_secs(23);
            loop {
                require(start.elapsed() < limit, "client close unconfirmed")?;
                let count = self.status()?;
                require(
                    start.elapsed() < limit && count >= baseline,
                    "UMNT observation",
                )?;
                if count > baseline {
                    break;
                }
                std::thread::sleep(
                    Duration::from_millis(250).min(limit.saturating_sub(start.elapsed())),
                );
            }
            let closed = self.control(
                "workspace.unmount",
                &self.receipt,
                V::map([("confirm_unc_closed", V::Bool(true))]),
            )?;
            require(
                text(&closed, "outcome")? == "export_closed"
                    && closed.get("unmounted") == Some(&V::Bool(false)),
                "client drain",
            )?;
            let ended = self.control("workspace.unmount", &self.receipt, V::map([]))?;
            require(
                ended.get_bool("unmounted") && text(&ended, "cleanup")? == "NOT_CLEANED",
                "terminal unmount",
            )?;
            println!("CHECK terminal unmount, NOT_CLEANED overlay retained");
            Ok(())
        }
    }

    fn address(value: &str) -> Result<Ipv4Addr> {
        let addr: Ipv4Addr = value.parse().map_err(|_| "IPv4 address")?;
        require(
            matches!(addr.octets(), [127, 0, 1..=254, 1..=254]),
            "private discovery address",
        )?;
        Ok(addr)
    }
    pub(super) fn run() -> Result<()> {
        let args: Vec<_> = std::env::args().skip(1).collect();
        let [base, a, b] = args.as_slice() else {
            return Err("expected a private parent and two loopback addresses".into());
        };
        let (a, b) = (address(a)?, address(b)?);
        require(a != b, "distinct discovery addresses")?;
        let fixture = Path::new(base).join("review");
        let _pinned = local(
            layerfs_api::home::pin_runtime_parents(&fixture),
            "fixture parent",
        )?;
        local(fs::create_dir(&fixture), "fresh review directory")?;
        let root = fixture.join("controller");
        let source = fixture.join("source");
        let runtime = fixture.join("runtime");
        local(fs::create_dir(&source), "empty project")?;
        local(fs::create_dir(&runtime), "private runtime")?;
        let initial = prepare(&root, &source)?;
        let data: Vec<u8> = (0..70169).map(|i| ((31 * i + 73) % 251) as u8).collect();
        let mut first = WindowsNfsSession::start(&root, PROJECT, &runtime.join("first"))
            .map_err(|e| format!("service startup ({})", e.code))?;
        println!("CHECK first service {}", first.process_id());
        let mut writer = View::open(&root, &first, a, true)?;
        require(writer.head == initial, "initial mount")?;
        writer.publish(&data)?;
        let head = writer.head.clone();
        writer.close()?;
        first
            .finish()
            .map_err(|e| format!("first exit ({})", e.code))?;

        let mut second = WindowsNfsSession::start(&root, PROJECT, &runtime.join("restart"))
            .map_err(|e| format!("restart ({})", e.code))?;
        println!("CHECK fresh service {}", second.process_id());
        let reader = View::open(&root, &second, b, false)?;
        require(reader.head == head, "reopened Branch")?;
        reader.verify(&data)?;
        reader.close()?;
        second
            .finish()
            .map_err(|e| format!("second exit ({})", e.code))?;
        println!("CHECK SDK read-only remount matched live Commit and both services exited");
        Ok(())
    }
}
