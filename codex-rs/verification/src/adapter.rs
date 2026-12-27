//! Single state machine for nested verification actions. The host resolves
//! authorized paths, rechecks file identity and retains command-log custody.
//! This owner can request the next literal launch but cannot execute it.
use crate::ledger::Job;
use crate::ledger::Ledger;
use crate::recorded::Query;
use crate::trace::Trace;
use crate::workload::Binding;
use crate::workload::Observation;
use crate::workload::Pin;
use crate::workload::Session;
use crate::workload::build::Build;
use crate::workload::build::BuildBinding;
use crate::workload::build::ChangedFiles;
use crate::workload::build::UnarmedReason;
use crate::workload::identity::endpoint;
use crate::workload::installed;
use crate::workload::installed::receipt_beside;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

const NOT_PREREQUISITE: &str = "not a prerequisite";
const PREREQUISITE_FAILED: &str = "prerequisite failed";
const NOT_CASE: &str = "not a workload case";

#[derive(Deserialize)]
#[serde(
    rename_all = "snake_case",
    tag = "action",
    content = "request",
    deny_unknown_fields
)]
pub enum Action {
    Recorded(Query),
    Trace(Trace),
    Preflight(Preflight),
    Begin(Begin),
    Advance(Empty),
    Abandon(Empty),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

#[derive(Deserialize)]
pub struct Preflight {
    #[serde(flatten)]
    recipe: Binding,
    build: Option<Build>,
}

#[derive(Deserialize)]
pub struct Begin {
    #[serde(flatten)]
    recipe: Binding,
    input_pins: Option<Vec<Pin>>,
}

/// Changed and deleted runnable files. The host knows them, so a caller does not
/// have to list each one to have it counted.
#[derive(Clone, Debug, Default)]
pub struct FileChanges {
    pub changed: BTreeSet<PathBuf>,
    pub removed: BTreeSet<PathBuf>,
}

impl FileChanges {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.removed.is_empty()
    }

    /// Declared files keep the stricter checks of the recipe that names them.
    async fn pin(self, inv: &impl EvidenceSource, recipe: &Binding) -> ChangedFiles {
        let declared = recipe
            .inputs
            .iter()
            .chain(&recipe.absent)
            .map(endpoint)
            .collect::<BTreeSet<_>>();
        let undeclared = |path: PathBuf| {
            let name = path.to_str()?.to_owned();
            (!declared.contains(&endpoint(&path))).then_some(name)
        };
        let mut pins = Vec::new();
        for path in self.changed.into_iter().filter_map(undeclared) {
            // An unreadable file stays open. It is no reason to refuse the build.
            if let Ok(sha256) = inv.checksum(&path).await {
                pins.push(Pin { path, sha256 });
            }
        }
        ChangedFiles {
            pins,
            removed: self.removed.into_iter().filter_map(undeclared).collect(),
        }
    }
}

pub trait EvidenceSource: Sync {
    fn checksum(&self, path: &str) -> impl Future<Output = Result<String, String>> + Send;
    /// Every changed file that has to run, including those that an earlier run covered.
    /// A new build replaces the program of that run and with it what the run proved.
    fn changed_files(&self) -> impl Future<Output = FileChanges> + Send;
    fn retained_stdout(
        &self,
        observation: &Observation,
    ) -> impl Future<Output = Option<Vec<u8>>> + Send;
    fn hydrate(path: &Path, line: &str, limit: usize) -> std::io::Result<String>;
}

async fn pins(
    inv: &impl EvidenceSource,
    paths: impl IntoIterator<Item = String>,
) -> Result<Vec<Pin>, String> {
    let mut result = Vec::new();
    for path in paths {
        let sha256 = inv.checksum(&path).await?;
        result.push(Pin { path, sha256 });
    }
    Ok(result)
}

pub async fn observe<E: EvidenceSource>(
    inv: &E,
    action: Action,
    ledger: &Ledger,
    cell_id: &str,
    key: &str,
    token: &CancellationToken,
    resolve: impl Fn(&str) -> Result<PathBuf, String> + Send + Sync,
) -> Result<Value, String> {
    let settle = |out: Value| {
        ledger.record(key.to_owned(), &out);
        out
    };
    let cancel = token.child_token();
    let _guard = cancel.clone().drop_guard();
    match action {
        Action::Recorded(q) => {
            let paths = q
                .paths
                .iter()
                .map(|p| resolve(p))
                .collect::<Result<_, _>>()?;
            tokio::task::spawn_blocking(move || {
                let scan = q.scan(paths, || cancel.is_cancelled(), E::hydrate)?;
                q.project(scan)
            })
            .await
            .map_err(|e| e.to_string())?
        }
        Action::Trace(t) => {
            let file = resolve(&t.trace)?;
            if file == resolve(&t.source)? {
                return Err("trace and source must be different".into());
            }
            let path = t.source.clone();
            let identity = inv.checksum(&path).await?;
            let src = json!({"sha256":identity,"path":path});
            let result = tokio::task::spawn_blocking(move || {
                t.observe(&src, &file, || cancel.is_cancelled())
            })
            .await
            .map_err(|e| e.to_string())??;
            if inv.checksum(&path).await? != identity {
                return Err("trace producer changed during verification".into());
            }
            Ok(settle(result))
        }
        Action::Preflight(Preflight { recipe, build }) => {
            recipe.preflight()?;
            let files = pins(inv, recipe.files().into_iter().skip(1)).await?;
            let changes = match build {
                Some(_) => inv.changed_files().await,
                None => FileChanges::default(),
            };
            let build_binding = match build {
                None => None,
                Some(_)
                    if changes.is_empty() && !recipe.inputs.iter().any(|s| s.ends_with(".rs")) =>
                {
                    Some(BuildBinding::Ordinary)
                }
                Some(build) if !Path::new(&build.program).is_absolute() => {
                    Some(BuildBinding::Unarmed {
                        reason: UnarmedReason::CompilerPathNotAbsolute,
                    })
                }
                Some(mut build) => Some(match inv.checksum(&build.program).await {
                    Err(_) => BuildBinding::Unarmed {
                        reason: UnarmedReason::CompilerUnreadable,
                    },
                    Ok(sha256) => {
                        let cwd = build.workdir.as_ref().or(recipe.workdir.as_ref());
                        build.workdir = Some(
                            resolve(cwd.map_or(".", String::as_str))?
                                .to_string_lossy()
                                .into_owned(),
                        );
                        let compiler = Pin {
                            path: build.program.clone(),
                            sha256,
                        };
                        let changed = changes.pin(inv, &recipe).await;
                        let pins = files.clone();
                        let prepared = tokio::task::spawn_blocking(move || {
                            build.prepare(&recipe, pins, changed, compiler, || cancel.is_cancelled())
                        });
                        match prepared.await.map_err(|e| e.to_string())? {
                            Ok(job) => {
                                ledger.arm_job(cell_id, Job::Build(job))?;
                                BuildBinding::Armed
                            }
                            Err(reason) => BuildBinding::Unarmed { reason },
                        }
                    }
                }),
            };
            let armed = build_binding.as_ref().is_some_and(BuildBinding::armed);
            let mut result = json!({"files":files,"armed":armed});
            if let Some(build_binding) = build_binding {
                result["build_binding"] = json!(build_binding);
            }
            Ok(result)
        }
        Action::Begin(Begin {
            mut recipe,
            input_pins,
        }) => {
            let build = if ledger.building(cell_id) {
                let transfer = ledger.claim(cell_id)?;
                let (Job::Build(mut job), receipt) = transfer.collect(&cancel).await? else {
                    return Err(NOT_PREREQUISITE.into());
                };
                let mut observed = receipt?;
                if observed.exit_code != 0 {
                    return Err(PREREQUISITE_FAILED.into());
                }
                if observed.stdout.is_none() {
                    observed.stdout = inv.retained_stdout(&observed).await;
                }
                // A file that moved on during the build stays open. The program
                // may hold either revision of it.
                for pin in std::mem::take(&mut job.changed.pins) {
                    if inv.checksum(&pin.path).await.as_ref() == Ok(&pin.sha256) {
                        job.changed.pins.push(pin);
                    }
                }
                Some((transfer, (job, observed)))
            } else {
                None
            };
            let (transfer, build) = build.unzip();
            // A program that the publisher installed needs no build to be known.
            let has_receipt = build.is_none() && receipt_beside(Path::new(&recipe.target)).is_some();
            let changed = if has_receipt {
                inv.changed_files().await.pin(inv, &recipe).await
            } else {
                ChangedFiles::default()
            };
            let mut files = pins(inv, recipe.files()).await?;
            if input_pins.is_some_and(|before| before != files[1..]) {
                return Err("input revision changed during prerequisite build".into());
            }
            let cwd = resolve(recipe.workdir.as_deref().unwrap_or("."))?
                .to_string_lossy()
                .into_owned();
            if let Some(ref mut q) = recipe.recording {
                for path in &mut q.paths {
                    *path = resolve(path)?.to_string_lossy().into_owned();
                }
            }
            let session = tokio::task::spawn_blocking(move || {
                let scan = recipe
                    .recording
                    .as_ref()
                    .map(|q| {
                        q.scan(
                            q.paths.iter().map(PathBuf::from).collect(),
                            || cancel.is_cancelled(),
                            E::hydrate,
                        )
                    })
                    .transpose()?;
                if let Some(s) = &scan {
                    for pin in &s.pins {
                        let path = pin["path"]
                            .as_str()
                            .ok_or("no recording identity")?
                            .to_owned();
                        let sha256 = pin["prefix_sha256"]
                            .as_str()
                            .ok_or("no recording digest")?
                            .to_owned();
                        if !recipe.inputs.contains(&path) {
                            recipe.inputs.push(path.clone());
                            files.push(Pin { path, sha256 });
                        }
                    }
                }
                let mut session = recipe.begin(files, cwd, scan)?;
                let cancelled = || cancel.is_cancelled();
                session.build_binding = match build {
                    Some((build, observed)) => Some(build.link(&mut session, observed, cancelled)),
                    None if has_receipt => installed::link(&mut session, changed, cancelled),
                    None => None,
                };
                Ok::<_, String>(session)
            })
            .await
            .map_err(|e| e.to_string())??;
            let error = if session.current().is_none() {
                None
            } else if !fresh(inv, &session).await {
                Some("stale before launch".into())
            } else {
                let launch = match transfer {
                    Some(transfer) => transfer.next(session)?,
                    None => ledger.arm(cell_id, session)?,
                };
                return Ok(json!({"launch":launch}));
            };
            match transfer {
                Some(transfer) => transfer.finish(key, session, error),
                None => Ok(ledger.finish_unlaunched(key, session, error)),
            }
        }
        Action::Abandon(_) => {
            let Some(session) = ledger.abandon(cell_id)? else {
                return Ok(json!({}));
            };
            Ok(settle(
                session.finish(Some("command collection did not settle".into())),
            ))
        }
        Action::Advance(_) => {
            let transfer = ledger.claim(cell_id)?;
            let (Job::Case(mut session), receipt) = transfer.collect(&cancel).await? else {
                return Err(NOT_CASE.into());
            };
            let observed = match receipt {
                Ok(mut o) => {
                    if o.stdout.is_none() {
                        o.stdout = inv.retained_stdout(&o).await;
                    }
                    session.observe(o)
                }
                Err(e) => Err(e),
            };
            let error = if let Err(error) = observed {
                Some(error)
            } else if !fresh(inv, &session).await {
                Some("workload input changed or unreadable".into())
            } else {
                None
            };
            if error.is_some() || session.current().is_none() {
                return transfer.finish(key, session, error);
            }
            Ok(json!({"launch":transfer.next(session)?}))
        }
    }
}

async fn fresh(inv: &impl EvidenceSource, session: &Session) -> bool {
    pins(
        inv,
        session
            .pins
            .iter()
            .map(|p| p.path.clone())
            .collect::<Vec<_>>(),
    )
    .await
    .is_ok_and(|current| current == session.pins && session.absences_hold())
}
