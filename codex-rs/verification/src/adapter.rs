//! Single state machine for nested verification actions. The host resolves
//! authorized paths, rechecks file identity and retains command-log custody.
//! This owner can request the next literal launch but cannot execute it.
use crate::ledger::Ledger;
use crate::recorded::Query;
use crate::trace::Trace;
use crate::workload::Binding;
use crate::workload::Observation;
use crate::workload::Pin;
use crate::workload::Session;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use std::path::Path;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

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
    Preflight(Binding),
    Begin(Begin),
    Advance(Empty),
    Abandon(Empty),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

#[derive(Deserialize)]
pub struct Begin {
    #[serde(flatten)]
    recipe: Binding,
    input_pins: Option<Vec<Pin>>,
}

pub trait EvidenceSource: Sync {
    fn checksum(&self, path: &str) -> impl Future<Output = Result<String, String>> + Send;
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
        Action::Preflight(binding) => {
            binding.preflight()?;
            let files = pins(inv, binding.files().into_iter().skip(1)).await?;
            Ok(json!({"files":files}))
        }
        Action::Begin(Begin {
            mut recipe,
            input_pins,
        }) => {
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
                recipe.begin(files, cwd, scan)
            })
            .await
            .map_err(|e| e.to_string())??;
            if session.current().is_none() {
                return Ok(settle(session.finish(None)));
            }
            if !fresh(inv, &session).await {
                return Ok(settle(session.finish(Some("stale before launch".into()))));
            }
            Ok(json!({"launch":ledger.arm(cell_id,session)?}))
        }
        Action::Abandon(_) => {
            let session = ledger.abandon(cell_id)?;
            Ok(settle(
                session.finish(Some("command collection did not settle".into())),
            ))
        }
        Action::Advance(_) => {
            let transfer = ledger.claim(cell_id)?;
            let (mut session, receipt) = transfer.collect(&cancel).await?;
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
                transfer.settle(None)?;
                return Ok(settle(session.finish(error)));
            }
            Ok(json!({"launch":transfer.settle(Some(session))?}))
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
    .is_ok_and(|current| current == session.pins)
}
