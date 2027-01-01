// Code Mode supplies the same admitted command owner for every case. Native
// verification constructs the finite schedule and authenticates the streams.
const observeEvidence = (action, request) =>
  capability("inspect_files")({operation:"verification",arguments:{action,request}});
// A command holds the workspace until its first yield. Hand it back early so
// other cells can continue; settlement compares every bound input again.
const releaseWorkspaceMs = 1000;

// A section arrives whole, up to this many rows. Printed, it shows the first ones.
const evidenceRowLimit = 5000, evidencePageRows = 1000, evidencePrintedRows = 32;
const evidencePins = paths => JSON.stringify(["evidence_pins", paths]);

Object.defineProperty(globalThis,"execution_evidence",{value:async function execution_evidence(request){
  const paths=request?.paths, key=evidencePins(paths);
  const whole=["offset","limit","pins","selection"].every(name=>request?.[name]===undefined);
  // A later page belongs to the recording as the first one found it, even if it grows meanwhile.
  const known=!whole && request.pins===undefined && request.selection===undefined && request.offset>0
    ? sessionFact(key) : undefined;
  const result=await observeEvidence("recorded",{...request,...(whole && {limit:evidencePageRows}),
    ...(known && {pins:JSON.parse(known)})});
  if (result.rows) sessionFact(key,JSON.stringify(result.pins));
  if (!whole || !result.rows) return result;
  while (result.next_offset!=null && result.rows.length<evidenceRowLimit) {
    const page=await observeEvidence("recorded",{...request,limit:evidencePageRows,offset:result.next_offset,pins:result.pins});
    result.rows.push(...page.rows);
    result.next_offset=page.next_offset;
  }
  result.complete=result.next_offset==null;
  if (result.rows.length>evidencePrintedRows) printing.display(result,()=>({...result,
    rows:result.rows.slice(0,evidencePrintedRows),rows_not_printed:result.rows.length-evidencePrintedRows}));
  return result;
}});

Object.defineProperty(globalThis,"verify_feature",{value:async function verify_feature(request){
  const {build,...recipe}=JSON.parse(JSON.stringify(request));
  let input_pins;
  let buildEvidence, buildPreflight, buildArmed;
  const withBuild = packet => {
    if (packet) {
      if (buildEvidence) packet.build=buildEvidence;
      if (buildPreflight && !packet.build_binding) {
        if (buildArmed) packet.build_preflight=buildPreflight;
        else packet.build_binding=buildPreflight;
      }
    }
    return packet;
  };
  const withBuildPreflight = cause => {
    if (buildPreflight && cause instanceof Error) {
      const evidence=cause.evidence??={};
      evidence.build_preflight=buildPreflight;
      if (buildEvidence) evidence.build=buildEvidence;
    }
    return cause;
  };
  if (build !== undefined) {
    if (!build || typeof build.program !== "string" || !Array.isArray(build.args) ||
        !build.args.every(arg=>typeof arg==="string" && !arg.includes("\0")))
      throw TypeError("invalid build prerequisite");
    const before=await observeEvidence("preflight",{recipe,build});
    buildPreflight=before.build_binding;
    buildArmed=before.armed;
    try {
      const result=await run_command({...before.build,
        workdir:build.workdir??recipe.workdir,yield_time_ms:releaseWorkspaceMs});
      if (!result.ok || result.exit_code!==0 || result.terminal.process_exited!==true ||
          result.terminal.output_drained!==true || result.terminal.completion_recovered)
        throw Object.assign(Error("build prerequisite did not settle"),{evidence:result});
      buildEvidence=result.terminal.output_reference;
      input_pins=before.files;
    } catch(cause) {
      if (buildArmed) {
        try { await observeEvidence("abandon",{}); } catch { /* preserve the original command */ }
      }
      throw withBuildPreflight(cause);
    }
  }
  let packet;
  try {
    packet=await observeEvidence("begin",{recipe,input_pins});
  } catch(cause) {
    throw withBuildPreflight(cause);
  }
  while (packet?.launch) {
    const {program,args,workdir,exit_code}=packet.launch;
    let result;
    try {
      const initial=await capability("exec_command")({program,args,workdir,yield_time_ms:releaseWorkspaceMs});
      result=await await_command(initial,{expected_exit_code:exit_code});
    } catch(cause) {
      // A mismatched exit is an observation, not grounds for repeating it.
      const terminal=cause.evidence?.terminal;
      if (!terminal || terminal.session_id!=null || terminal.process_exited!==true ||
          terminal.output_drained!==true || terminal.shutdown!=null || terminal.error) {
        let evidence;
        try { evidence=await observeEvidence("abandon",{}); } catch { /* keep original custody */ }
        throw Object.assign(Error("workload execution did not settle",{cause}),{evidence:withBuild(evidence),execution:cause.evidence});
      }
      result=cause.evidence;
    }
    const terminal=result.terminal;
    if (terminal?.session_id!=null || terminal?.shutdown!=null || terminal?.error ||
        terminal?.process_exited!==true || terminal.output_drained!==true ||
        terminal.completion_recovered) {
      let evidence;
      try { evidence=await observeEvidence("abandon",{}); } catch { /* keep original custody */ }
      throw Object.assign(Error("no fresh terminal receipt"),{evidence:withBuild(evidence),execution:result});
    }
    packet=await observeEvidence("advance",{});
  }
  withBuild(packet);
  if (!packet || packet.status!==FeatureStatus.Verified)
    throw Object.assign(Error("workload not verified: "+(packet?.status??"missing native evidence")),{evidence:packet});
  return packet;
}});
