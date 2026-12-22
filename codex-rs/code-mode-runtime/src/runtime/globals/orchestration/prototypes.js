(() => {
  const WorkflowStatus = Object.freeze({
    Started: "started", Fulfilled: BatchStatus.Fulfilled, Unresolved: "unresolved",
  });
  const expose = (name, value) => Object.defineProperty(globalThis, name, {value});
  const inspect = (operation, args) => capability("inspect_files")({operation, arguments:args});
  const query = async ({paths, ...query}) => {
    const sources = Array.from(paths);
    const result = await inspect("query_structured", {paths:sources, query});
    // This consumer can verify delivery of the reduced population, not
    // semantic correctness of arbitrary field mappings or external traces.
    const proof = result.feature_evidence;
    if (!proof || proof.feature !== "structured_query.population")
      throw Object.assign(Error("query producer evidence unavailable"),{evidence:result});
    const covered = proof.files === sources.length && sources.every(p=>Object.hasOwn(result.pins,p)) &&
      result.groups.reduce((n,g)=>n+g.count,0) === proof.reduced_rows &&
      result.rows.length + result.rows_omitted === result.matched && result.matched === proof.reduced_rows;
    const feature_evidence={...proof,consumer:"query_structured",status:covered?FeatureStatus.Verified:FeatureStatus.Regressed};
    if (!covered) throw Object.assign(Error("query population changed during delivery"),{evidence:feature_evidence});
    return {...result,feature_evidence};
  };
  expose("query_structured", query);
  // Dispatch through the ordinary shell owner. The compiler gets a private,
  // create-only target; the snapshot uses copies, never mutable hardlink aliases.
  expose("seal_workspace_build", async ({workdir="codex-rs"}={})=>{
    const manifest = async (lane="",pre="") => {
      const result = await run_command({workdir,program:"pwsh",args:["-NoProfile","-Command",
        String.raw`$ErrorActionPreference='Stop'
$root=git rev-parse --show-toplevel
if($LASTEXITCODE -or !$root){throw 'Git checkout required'}
$head=git rev-parse HEAD
if($LASTEXITCODE){throw 'HEAD unavailable'}
$names=git -c core.quotePath=false ls-files --cached --others --exclude-standard --full-name -- ':/**'
if($LASTEXITCODE){throw 'manifest enumeration failed'}
$manifest=[ordered]@{"@git:HEAD"=$head}
foreach($n in $names){
  if($n.StartsWith('"') -or [IO.Path]::IsPathRooted($n)){throw 'unsupported manifest path'}
  $p=Join-Path $root $n
  if(!(Test-Path -LiteralPath $p)){ $manifest[$n]='missing';continue }
  if(!(Test-Path -LiteralPath $p -PathType Leaf)){throw "unresolved input: $n"}
  $manifest[$n]=(Get-FileHash -LiteralPath $p -Algorithm SHA256).Hash
}
$dir=Join-Path $root '.local/scratch/sealed-builds'
$lane=$env:KD4_BUILD_LANE
if(!$lane){
  $lane=(New-Item -Type Directory -Path (Join-Path $dir ([guid]::NewGuid().ToString()))).FullName
  [IO.File]::WriteAllText("$lane/before.json",($manifest|ConvertTo-Json -Compress))
  [pscustomobject]@{lane=$lane;head=$head;inputs=$manifest.Count;pre=(Get-FileHash "$lane/before.json").Hash}|ConvertTo-Json -Compress
  return
}
$before=Get-Content -Raw -LiteralPath "$lane/before.json"|ConvertFrom-Json -AsHashtable
if((Get-FileHash "$lane/before.json").Hash -ne $env:KD4_PRE){throw 'manifest changed'}
$drift=@(foreach($n in (@($before.Keys)+@($manifest.Keys)|Sort-Object -Unique)){if($before[$n] -cne $manifest[$n]){$n}})
if($drift.Count){[pscustomobject]@{sealed=$false;drift_paths=$drift}|ConvertTo-Json -Compress;return}
$stage=(New-Item -Type Directory -Path "$lane/staging").FullName
$hashes=[ordered]@{}
foreach($name in 'codex.exe','codex-code-mode-host.exe'){
  $original="$lane/target/debug/$name"
  $hashes[$name]=(Get-FileHash -LiteralPath $original).Hash
  Copy-Item -LiteralPath $original -Destination $stage
  if((Get-FileHash -LiteralPath "$stage/$name").Hash -ne $hashes[$name]){throw 'artifact drift'}
  (Get-Item -LiteralPath "$stage/$name").IsReadOnly=$true
}
[IO.File]::WriteAllText("$lane/after.json",($manifest|ConvertTo-Json -Compress))
$post=(Get-FileHash "$lane/after.json").Hash
$payload=([ordered]@{head=$head;pre_manifest=$env:KD4_PRE;post_manifest=$post;artifacts=$hashes;lane=$lane}|ConvertTo-Json -Compress)
$data=[Text.Encoding]::UTF8.GetBytes($payload)
$signer=[Security.Cryptography.ECDsa]::Create()
try{
  $sig=$signer.SignData($data,[Security.Cryptography.HashAlgorithmName]::SHA256)
  if(!$signer.VerifyData($data,$sig,[Security.Cryptography.HashAlgorithmName]::SHA256)){throw 'signature failure'}
  $receipt=[ordered]@{payload=$payload;signature=[Convert]::ToBase64String($sig);public_key=[Convert]::ToBase64String($signer.ExportSubjectPublicKeyInfo())}
  [IO.File]::WriteAllText("$stage/provenance.json",($receipt|ConvertTo-Json -Compress))
}finally{$signer.Dispose()}
$id=[Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($data))
[IO.Directory]::Move($stage,"$lane/$id")
[pscustomobject]@{sealed=$true;path="$lane/$id";receipt=$receipt}|ConvertTo-Json -Compress`],env:{KD4_BUILD_LANE:lane,KD4_PRE:pre}});
      if (result.ok !== true || result.streams_complete !== true)
        throw Object.assign(Error("manifest command failed or output incomplete"),{evidence:result});
      return JSON.parse(result.stdout);
    };
    const before=await manifest();
    if (!before.lane || !before.pre) throw Error("missing manifest identity");
    const build=await run_command({workdir,program:"cargo",
      args:["build","--locked","-p","codex-cli","--bin","codex","-p","codex-code-mode-host","--bin","codex-code-mode-host"],
      env:{CARGO_TARGET_DIR:before.lane+"/target"}});
    if (build.ok !== true)
      throw Object.assign(Error("sealed build requires a successful fresh compilation"),{evidence:{before,build}});
    return {before,build:build.terminal,...await manifest(before.lane,before.pre)};
  });
  expose("revert_owned_changes", async ({turns,paths,dry_run=true}={})=>{
    if (typeof dry_run!=="boolean") throw TypeError("dry_run must be boolean");
    const args={};
    if (turns!==undefined) args.turns=turns;
    if (paths!==undefined) args.paths=paths;
    const preview=await capability("workspace_ledger")(args);
    if (dry_run || preview.conflicts.length || !Object.keys(preview.plan).length) return preview;
    return apply_patch_plan(preview.plan);
  });

  // A feature trace is an ordered chain, not a count of successful processes.
  // Producers emit {source_sha256,feature,id,stage,value} at the actual branch
  // and at the consumer. Never correlate across runs, binaries or features.
  const digest = async path => {
    const result = await inspect("checksum", {path});
    if (!/^[a-f0-9]{64}$/.test(result.sha256)) throw Error("missing source identity");
    return result;
  };
  const scalar = v => typeof v === "string" || typeof v === "boolean" || Number.isFinite(v);
  const verify = async ({source, trace, feature, trigger, consumer, expected}) => {
    if (![source,trace,feature,trigger,consumer].every(v => typeof v === "string" && v) ||
        trigger === consumer || !scalar(expected)) throw TypeError("invalid feature binding");
    const before = await digest(source);
    const result = await query({paths:[trace],format:"jsonl",limit:1000,malformed_rows:"report",
      filter:{all:[{pointer:"/feature",op:"eq",value:feature},
        {pointer:"/source_sha256",op:"eq",value:before.sha256},
        {pointer:"/stage",in:[trigger,consumer]}]},
      select:{id:"/id",stage:"/stage",value:"/value"}});
    const pending = new Map(), seen = new Set(), outcomes = [];
    let invalid = false;
    for (const {fields:{stage,id,value},locator} of result.rows) {
      if (typeof id !== "string" || !id) { invalid = true; continue; }
      if (stage === trigger) {
        if (seen.has(id)) invalid = true;
        seen.add(id);
        pending.set(id,locator);
      } else if (pending.has(id) && scalar(value)) {
        outcomes.push({id,trigger:pending.get(id),consumer:locator,value,matched:value===expected});
        pending.delete(id);
      } else invalid = true;
    }
    const current = await digest(source);
    const gaps = {invalid, changed:current.sha256 !== before.sha256,
      malformed:result.malformed, tail_bytes:result.pins[trace].tail_bytes,
      omitted:result.rows_omitted, missing_consumers:[...pending.keys()]};
    const incomplete = invalid || gaps.changed || gaps.malformed || gaps.tail_bytes || gaps.omitted || pending.size;
    const status = !seen.size ? (incomplete ? FeatureStatus.Indeterminate : FeatureStatus.NotExercised) :
      !invalid && !gaps.changed && outcomes.some(r => !r.matched) ? FeatureStatus.Regressed :
      incomplete ? FeatureStatus.ExercisedButUnverified : FeatureStatus.Verified;
    return {feature,source:before,trace:result.pins,expected,status,gaps,outcomes};
  };
  expose("verify_feature", verify);

  // Session JSON, not eval or durable authority. Only read-only operations are
  // replayable. Other actions must stay with their original operation owners.
  const types = {string:v=>typeof v==="string",boolean:v=>typeof v==="boolean",
    number:Number.isFinite,array:Array.isArray,object:v=>v!==null && typeof v==="object" && !Array.isArray(v)};
  const typed = (shape, values) => {
    if (!types.object(shape) || !types.object(values)) throw TypeError("expected workflow object");
    for (const [k,t] of Object.entries(shape)) {
      if (!Object.hasOwn(types,t) || !Object.hasOwn(values,k) || !types[t](values[k])) {
        const actual = !Object.hasOwn(values,k) ? "missing" : Array.isArray(values[k]) ? "array" :
          values[k]===null ? "null" : typeof values[k];
        throw TypeError("workflow field "+k+": expected "+t+", received "+actual);
      }
    }
  };
  const key = name => {
    if (typeof name !== "string" || !/^[\w.-]{1,100}$/.test(name)) throw TypeError("invalid workflow name");
    return "workflow:"+name;
  };
  const operations = new Map([
    ["query",query],["verify",verify],["checksum",args=>digest(args.path)],
    ["read",args=>capability("read_file")(args)],["project",args=>args],
  ]);
  expose("register_workflow",(name,{inputs,nodes})=>{
    const k=key(name);
    if (load(k)!==undefined || !types.object(inputs) || !Array.isArray(nodes) || !nodes.length ||
        nodes.some(n=>!operations.has(n.op) || !types.object(n.output) || !types.object(n.args)))
      throw TypeError("expected new workflow, typed inputs and declarative read nodes");
    store(k,{inputs,nodes});
    return k;
  });
  const active = new Set();
  expose("run_workflow",async(name,inputs,runId)=>{
    const definition=load(key(name)), k=key(name)+":"+key(runId);
    typed(definition.inputs, inputs);
    const identity=JSON.stringify({definition,inputs});
    inputs=JSON.parse(identity).inputs;
    const state=load(k) ?? {identity,receipts:{}};
    if (state.identity!==identity || active.has(k)) throw Error("different or busy run; use a fresh run ID");
    active.add(k);
    try {
      // Receipt order must survive a failed sibling or a skipped dependent.
      // A cell-local "fresh" set cannot detect a refresh from a previous run.
      state.revision ??= 0;
      return await run_graph(definition.nodes.map(({id,op,args,deps=[],output})=>({
        id,deps,requires:op==="project"?[]:[op==="read"?"read_file":"inspect_files"],
        async run(values) {
          const bind=v=>{
            if (Array.isArray(v)) return v.map(bind);
            if (!types.object(v)) return v;
            if (!Object.hasOwn(v,"$ref")) return Object.fromEntries(Object.entries(v).map(([k,x])=>[k,bind(x)]));
            const [root,...parts]=v.$ref;
            return parts.reduce((obj,p)=>{
              if (obj==null || !Object.hasOwn(obj,p)) throw Error("missing workflow input");
              return obj[p];
            },root==="$input"?inputs:values[root]);
          };
          const request=bind(args);
          const prior=state.receipts[id];
          if (prior?.status===WorkflowStatus.Fulfilled && deps.every(d=>
              Number.isSafeInteger(prior.revision) && prior.revision > (state.receipts[d].revision ?? 0))) {
            const old=prior.value;
            if (op==="project" || (op==="read" && old.source_sha256 && !request.revision &&
                old.source_sha256===(await digest(request.path)).sha256) ||
                (op==="query" && !request.after && await Promise.allSettled(request.paths.map(async path=>{
                  const pin=old.pins[path];
                  return !path.startsWith("artifact:") && !pin.tail_bytes && pin.prefix_sha256===(await digest(path)).sha256;
                })).then(checks=>{
                  const failed=checks.find(check=>check.status===BatchStatus.Rejected);
                  if (failed) throw failed.reason;
                  return checks.every(check=>check.value===true);
                }))) return old;
          }
          const revision=++state.revision;
          const record=(status,extra={})=>{
            Object.defineProperty(state.receipts,id,{enumerable:true,configurable:true,value:{status,op,deps,revision,...extra}});
            store(k,state);
          };
          record(WorkflowStatus.Started);
          try {
            const value=await operations.get(op)(request);
            if (value?.tool_failure || value?.success===false || value?.read_mode===ReadMode.NotFound)
              throw Object.assign(Error("read failed"),{evidence:value});
            try { typed(output,value); }
            catch (error) { throw Object.assign(error,{evidence:value}); }
            if (op==="verify" && value.status!==FeatureStatus.Verified)
              throw Object.assign(Error("feature "+value.status),{evidence:value});
            record(WorkflowStatus.Fulfilled,{value});
            return value;
          } catch(error) {
            record(WorkflowStatus.Unresolved,{reason:String(error),evidence:error.evidence});
            throw error;
          }
        }
      })));
    } finally { active.delete(k); }
  });
})();
