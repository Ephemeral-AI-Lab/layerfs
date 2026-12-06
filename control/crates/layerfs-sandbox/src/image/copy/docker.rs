//! The host's Docker, as the image copies read it (D3): the `docker` CLI the
//! machines find (`PATH`, then the fallback folders), pointed at the socket
//! the `docker` machine uses (its recorded one, else the host's automatic
//! choice: `layerfs_machine::docker_socket`), whatever machine an image is
//! going to, so the machine and its images are in one Engine. Reads have a
//! deadline; nothing here pulls or builds an image.
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long one Docker read may take.
pub const READ: Duration = Duration::from_secs(10);

/// The host's Docker CLI.
#[derive(Clone, Debug)]
pub struct Docker {
    /// The `docker` executable, or `None` when it is not installed.
    program: Option<PathBuf>,
    /// The `-H` argument.
    host: Option<String>,
    /// The `PATH` it runs with: the machines' tool search path.
    path: Option<std::ffi::OsString>,
}

/// Why a Docker read failed.
#[derive(Clone, Debug, PartialEq)]
pub enum Failure {
    /// No `docker` on the search path.
    NotInstalled,
    /// The Engine did not answer (not running, or past the deadline).
    NotRunning(String),
    /// Docker answered that the object does not exist.
    Missing(String),
    /// The OS refused to start a reader or measurement thread.
    ThreadStart(String),
    /// Any other failure.
    Error(String),
}

impl Failure {
    /// Its `reason` as `machine.images` names it.
    pub fn reason(&self) -> &'static str {
        match self {
            Failure::NotInstalled => "not-installed",
            Failure::NotRunning(_) => "not-running",
            _ => "error",
        }
    }

    /// Its message for people.
    pub fn message(&self) -> String {
        match self {
            Failure::NotInstalled => {
                "docker is not on the search path or in the fallback folders".to_owned()
            }
            Failure::NotRunning(m)
            | Failure::Missing(m)
            | Failure::ThreadStart(m)
            | Failure::Error(m) => m.clone(),
        }
    }

    /// The refusal of a call that needed Docker: `Unavailable` `{what:
    /// 'docker'}`, or `InvalidInput` when Docker has no such image.
    pub fn refusal(&self, reference: &str) -> SdkRefusal {
        match self {
            Failure::Missing(_) => refused(
                "InvalidInput",
                format!("Docker has no image {reference} (docker image ls lists them)"),
            ),
            other => crate::image::list::refused_with(
                "Unavailable",
                format!("Docker cannot be read: {}", other.message()),
                SdkValue::map([("what", SdkValue::text("docker"))]),
            ),
        }
    }
}

impl Docker {
    /// The Docker the home's `docker` machine uses: the `docker` its
    /// adapter finds, on the socket it starts on.
    #[cfg(feature = "machine")]
    pub fn of(home: &Path) -> Result<Self, SdkRefusal> {
        let tools = layerfs_machine::machine_tools(home)?;
        let program = layerfs_machine::platform::find_tool(&tools, "docker");
        let host = format!("unix://{}", tools.docker_socket.display());
        Ok(Self {
            path: Some(tools.path),
            ..Self::at(program, Some(host))
        })
    }

    /// Without the machine adapters (a worker's build): the `docker` on
    /// `PATH`, on the socket the `docker` record names, else its default.
    #[cfg(not(feature = "machine"))]
    pub fn of(home: &Path) -> Result<Self, SdkRefusal> {
        let socket = layerfs_machine::record::machine::MachineRecord::read(home, "docker")?
            .and_then(|r| r.docker().map(str::to_owned));
        let path = std::env::var_os("PATH").unwrap_or_default();
        let program = std::env::split_paths(&path)
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.join("docker"))
            .find(|p| p.is_file());
        Ok(Self::at(program, socket.map(|s| format!("unix://{s}"))))
    }

    /// A Docker CLI at `program`, pointed at `host` (tests use a stand-in).
    pub fn at(program: Option<PathBuf>, host: Option<String>) -> Self {
        Self {
            program,
            host,
            path: None,
        }
    }

    /// `docker [-H host] args...`.
    pub fn command(&self, args: &[&str]) -> Result<Command, Failure> {
        let program = self.program.as_ref().ok_or(Failure::NotInstalled)?;
        let mut command = Command::new(program);
        if let Some(path) = &self.path {
            command.env("PATH", path);
        }
        if let Some(host) = &self.host {
            command.arg("-H").arg(host);
        }
        command.args(args).stdin(Stdio::null());
        Ok(command)
    }

    /// Runs `docker args...` to its end within `deadline`: its stdout. Both
    /// pipes are read on threads admitted before `docker` starts, so a
    /// thread the OS refuses ends the read before anything ran.
    pub fn read(&self, args: &[&str], deadline: Duration) -> Result<String, Failure> {
        let mut command = self.command(args)?;
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let (out, err) =
            readers().map_err(|error| Failure::ThreadStart(format!("docker: {error}")))?;
        let mut child = command
            .spawn()
            .map_err(|e| Failure::Error(format!("docker: {e}")))?;
        let out = out.reading(child.stdout.take());
        let err = err.reading(child.stderr.take());
        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if start.elapsed() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Failure::NotRunning(format!(
                        "docker {} did not answer within {} s",
                        args.first().copied().unwrap_or(""),
                        deadline.as_secs()
                    )));
                }
                Err(e) => return Err(Failure::Error(format!("docker: {e}"))),
            }
        };
        let (out, err) = (
            out.join().unwrap_or_default(),
            err.join().unwrap_or_default(),
        );
        if status.success() {
            return Ok(out);
        }
        let message = err.trim().to_owned();
        let lower = message.to_lowercase();
        Err(
            if lower.contains("no such image") || lower.contains("no such object") {
                // a batched inspect answers the images it found
                if !out.trim().is_empty() {
                    return Ok(out);
                }
                Failure::Missing(message)
            } else if lower.contains("cannot connect")
                || lower.contains("is the docker daemon running")
            {
                Failure::NotRunning(message)
            } else {
                Failure::Error(message)
            },
        )
    }

    /// `docker image inspect` of each of `references`, in one call.
    pub fn inspect(&self, references: &[&str]) -> Result<Vec<Inspected>, Failure> {
        let mut args = vec!["image", "inspect", "--format", "{{json .}}"];
        args.extend_from_slice(references);
        let out = self.read(&args, READ)?;
        Ok(out
            .lines()
            .filter_map(|line| layerfs_home::json::parse(line).ok())
            .filter_map(|value| Inspected::of(&value))
            .collect())
    }

    /// The tagged images this Docker holds, inspected: one `docker image ls`
    /// and one batched `docker image inspect`. Untagged images are left out.
    pub fn images(&self) -> Result<Vec<Inspected>, Failure> {
        let listed = self.read(
            &["image", "ls", "--format", "{{.Repository}}:{{.Tag}}"],
            READ,
        )?;
        let mut refs: Vec<&str> = listed
            .lines()
            .map(str::trim)
            .filter(|r| !r.is_empty() && !r.contains("<none>"))
            .collect();
        refs.sort();
        refs.dedup();
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let mut images: Vec<Inspected> = Vec::new();
        for image in self.inspect(&refs)? {
            match images.iter_mut().find(|i| i.id == image.id) {
                Some(known) => {
                    known.refs.extend(image.refs);
                    known.refs.sort();
                    known.refs.dedup();
                }
                None => images.push(image),
            }
        }
        self.measure(&mut images)?;
        Ok(images)
    }

    /// The bytes image `id`'s layers unpack to: the sum of `docker history`'s
    /// layer sizes, `Ok(None)` when Docker does not answer within `deadline`,
    /// or `Err` when a reader thread cannot start.
    pub fn unpacked(&self, id: &str, deadline: Duration) -> Result<Option<u64>, Failure> {
        let args = [
            "history",
            "--no-trunc",
            "--human=false",
            "--format",
            "{{.Size}}",
            id,
        ];
        let out = match self.read(&args, deadline) {
            Ok(out) => out,
            Err(failure @ Failure::ThreadStart(_)) => return Err(failure),
            Err(_) => return Ok(None),
        };
        let mut layers = out.lines().map(str::trim).filter(|l| !l.is_empty());
        let sum = layers.try_fold(None, |sum: Option<u64>, layer| {
            let size = layer.parse::<u64>().ok()?;
            Some(Some(sum.unwrap_or(0).saturating_add(size)))
        });
        Ok(sum.flatten())
    }

    /// Raises each image's `size` to what its layers unpack to (D8): with
    /// Docker's containerd image store, `docker image inspect`'s `Size` is
    /// the compressed content, a third of what a copy sends. One `docker
    /// history` per image, eight at a time, all within [`READ`]; an image
    /// Docker does not measure in time keeps the size `inspect` gave. One
    /// image alone is measured here, on no thread. When the OS refuses one
    /// of the threads, those that started are joined and the refusal is the
    /// answer.
    pub fn measure(&self, images: &mut [Inspected]) -> Result<(), Failure> {
        let start = Instant::now();
        let history = |part: &mut [Inspected]| -> Result<(), Failure> {
            for image in part {
                let left = READ.saturating_sub(start.elapsed());
                if left.is_zero() {
                    return Ok(());
                }
                if let Some(n) = self.unpacked(&image.id, left)? {
                    image.size = image.size.max(n);
                }
            }
            Ok(())
        };
        if images.len() <= 1 {
            return history(images);
        }
        let per = images.len().div_ceil(8);
        std::thread::scope(|scope| {
            let mut threads = Vec::new();
            for part in images.chunks_mut(per) {
                let thread = std::thread::Builder::new()
                    .name("layerfs-image-size".into())
                    .spawn_scoped(scope, move || history(part));
                match thread {
                    Ok(thread) => threads.push(thread),
                    // a thread the OS refused: no further part is started
                    Err(error) => {
                        for thread in threads {
                            let _ = thread.join();
                        }
                        return Err(Failure::ThreadStart(format!("docker: {error}")));
                    }
                }
            }
            let mut failure: Option<Failure> = None;
            for thread in threads {
                match thread.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        if failure.is_none() {
                            failure = Some(error);
                        }
                    }
                    Err(_) => {
                        if failure.is_none() {
                            failure =
                                Some(Failure::Error("docker image measurement panicked".into()));
                        }
                    }
                }
            }
            match failure {
                Some(error) => Err(error),
                None => Ok(()),
            }
        })
    }

    /// Starts `docker args...` with its stdout to read as it comes.
    pub fn stream(&self, args: &[&str]) -> Result<Child, Failure> {
        let mut command = self.command(args)?;
        command.stdout(Stdio::piped()).stderr(Stdio::null());
        command
            .spawn()
            .map_err(|e| Failure::Error(format!("docker: {e}")))
    }
}

/// `docker`'s two readers, or the refusal of the first the OS did not
/// admit; the other, admitted, ends with its sender.
fn readers() -> io::Result<(Drain<ChildStdout>, Drain<ChildStderr>)> {
    let out = Drain::admit("layerfs-docker-out")?;
    let err = Drain::admit("layerfs-docker-err")?;
    Ok((out, err))
}

/// A pipe read to its end on a thread of its own. The thread is admitted
/// before the pipe exists, so a refused start ends the read with nothing
/// running; admitted and never handed its pipe, it ends at once.
struct Drain<R> {
    pipe: mpsc::Sender<Option<R>>,
    thread: std::thread::JoinHandle<String>,
}

impl<R: Read + Send + 'static> Drain<R> {
    fn admit(name: &str) -> io::Result<Self> {
        let (pipe, received) = mpsc::channel::<Option<R>>();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let mut text = String::new();
                if let Ok(Some(mut pipe)) = received.recv() {
                    let _ = pipe.read_to_string(&mut text);
                }
                text
            })?;
        Ok(Self { pipe, thread })
    }

    /// Hands `pipe` to the thread; the handle of its reading.
    fn reading(self, pipe: Option<R>) -> std::thread::JoinHandle<String> {
        let _ = self.pipe.send(pipe);
        self.thread
    }
}

/// What `docker image inspect` says of one image.
#[derive(Clone, Debug, PartialEq)]
pub struct Inspected {
    /// Its Docker image Id, `sha256:<64 hex>`.
    pub id: String,
    /// Its tags.
    pub refs: Vec<String>,
    /// `linux`, ...
    pub os: String,
    /// `arm64`, `amd64`, ...
    pub architecture: String,
    /// Its size: what its layers unpack to once [`Docker::measure`]d,
    /// else `docker image inspect`'s `Size` (the compressed content with the
    /// containerd image store).
    pub size: u64,
    /// `Env`, `WorkingDir`, `User`, `Entrypoint`, `Cmd`.
    pub config: SdkValue,
}

impl Inspected {
    /// Reads one `{{json .}}` line.
    pub fn of(value: &SdkValue) -> Option<Self> {
        let id = value
            .get_text("Id")
            .filter(|id| crate::image::cache::digest(id))?;
        let config = value.get("Config");
        let field = |name: &str| {
            config
                .and_then(|c| c.get(name))
                .cloned()
                .unwrap_or(SdkValue::Null)
        };
        Some(Self {
            id: id.to_owned(),
            refs: crate::image::cache::texts(value.get("RepoTags"))
                .into_iter()
                .filter(|r| !r.contains("<none>"))
                .collect(),
            os: value.get_text("Os").unwrap_or("").to_owned(),
            architecture: value.get_text("Architecture").unwrap_or("").to_owned(),
            size: value.get_int("Size").unwrap_or(0).max(0) as u64,
            config: SdkValue::map([
                ("Env", field("Env")),
                ("WorkingDir", field("WorkingDir")),
                ("User", field("User")),
                ("Entrypoint", field("Entrypoint")),
                ("Cmd", field("Cmd")),
            ]),
        })
    }
}

/// The bytes a copy of an image of `size` needs on its machine (D8): the
/// staged tar and the unpacked tree, with 5% to spare.
pub fn need(size: u64) -> u64 {
    (size as u128 * 2 * 105).div_ceil(100) as u64
}

/// `machine.images`' Docker part for a machine of `architecture` with
/// `free` bytes: `(docker, available)`. Images already in `held` (by id, or
/// by a ref one of them lists) are left out; a Docker failure fills
/// `docker.available: false` and never fails the call.
pub fn candidates(
    docker: &Docker,
    architecture: &str,
    free: Option<u64>,
    held: &[(String, Vec<String>)],
) -> (SdkValue, Vec<SdkValue>) {
    let images = match docker.images() {
        Ok(images) => images,
        Err(failure) => {
            return (
                SdkValue::map([
                    ("available", SdkValue::Bool(false)),
                    ("reason", SdkValue::text(failure.reason())),
                    ("message", SdkValue::text(failure.message())),
                ]),
                Vec::new(),
            )
        }
    };
    let known = |image: &Inspected| {
        held.iter().any(|(id, refs)| {
            *id == image.id
                || image.refs.iter().any(|r| refs.contains(r))
                // the bundle image loaded into Docker by the docker machine
                || image.refs.iter().any(|r| {
                    r.strip_prefix("layerfs-cache/sandbox:")
                        .is_some_and(|hex| id.strip_prefix("sha256:") == Some(hex))
                })
        })
    };
    let rows = images
        .into_iter()
        .filter(|image| !image.refs.is_empty() && !known(image))
        .map(|image| {
            let need = need(image.size);
            let reason = if image.os != "linux" {
                Some(("os", image.os.clone()))
            } else if image.architecture != architecture {
                Some(("arch", image.architecture.clone()))
            } else {
                None
            };
            let mut fields = vec![
                ("id".to_owned(), SdkValue::text(&image.id)),
                (
                    "refs".to_owned(),
                    SdkValue::List(image.refs.into_iter().map(SdkValue::Text).collect()),
                ),
                ("size".to_owned(), SdkValue::Int(image.size as i64)),
                ("os".to_owned(), SdkValue::text(&image.os)),
                (
                    "architecture".to_owned(),
                    SdkValue::text(&image.architecture),
                ),
                ("usable".to_owned(), SdkValue::Bool(reason.is_none())),
                ("need".to_owned(), SdkValue::Int(need as i64)),
                (
                    "fits".to_owned(),
                    SdkValue::Bool(free.is_none_or(|free| need <= free)),
                ),
            ];
            if let Some((kind, value)) = reason {
                fields.push((
                    "reason".to_owned(),
                    SdkValue::map([
                        ("kind", SdkValue::text(kind)),
                        ("value", SdkValue::Text(value)),
                    ]),
                ));
            }
            SdkValue::Map(fields)
        })
        .collect();
    (SdkValue::map([("available", SdkValue::Bool(true))]), rows)
}
