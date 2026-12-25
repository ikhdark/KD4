// Code Mode supplies the same admitted command owner for every arm. Native
// verification constructs the finite schedule and authenticates the streams.
const observeEvidence = (action, request) =>
  capability("inspect_files")({operation:"verification",arguments:{action,request}});

Object.defineProperty(globalThis,"execution_evidence",{value:async function execution_evidence(request){
  return await observeEvidence("recorded",request);
}});

async function verifyTrace(request) {
  if (!request || "target" in request || "cases" in request)
    throw TypeError("a workload cannot be launched from a registered read workflow");
  return await observeEvidence("trace",request);
}

Object.defineProperty(globalThis,"verify_feature",{value:async function verify_feature(request){
  if (!request || !("target" in request || "cases" in request)) return verifyTrace(request);
  const {build,...binding}=JSON.parse(JSON.stringify(request));
  let buildEvidence;
  if (build !== undefined) {
    if (!build || typeof build.program !== "string" || !Array.isArray(build.args) ||
        !build.args.every(arg=>typeof arg==="string" && !arg.includes("\0")))
      throw TypeError("invalid build prerequisite");
    const before=await observeEvidence("preflight",binding);
    const result=await run_command({program:build.program,args:build.args,
      workdir:build.workdir??binding.workdir});
    if (!result.ok || result.exit_code!==0 || result.terminal.process_exited!==true ||
        result.terminal.output_drained!==true || result.compilation_evidence_reused ||
        result.terminal.completion_recovered)
      throw Object.assign(Error("build prerequisite did not settle"),{evidence:result});
    buildEvidence=result.terminal.output_reference;
    binding.input_pins=before.files;
  }
  let packet=await observeEvidence("begin",binding);
  while (packet?.launch) {
    const {program,args,workdir,exit_code}=packet.launch;
    let result;
    try {
      const initial=await capability("exec_command")({program,args,workdir});
      result=await await_command(initial,{expected_exit_code:exit_code});
    } catch(cause) {
      // A mismatched exit is an observation, not grounds for repeating it.
      const terminal=cause.evidence?.terminal;
      if (!terminal || terminal.session_id!=null || terminal.process_exited!==true ||
          terminal.output_drained!==true || terminal.shutdown!=null || terminal.error) {
        let evidence;
        try { evidence=await observeEvidence("abandon",{}); } catch { /* keep original custody */ }
        throw Object.assign(Error("workload execution did not settle",{cause}),{evidence,execution:cause.evidence});
      }
      result=cause.evidence;
    }
    const terminal=result.terminal;
    if (terminal?.session_id!=null || terminal?.shutdown!=null || terminal?.error ||
        terminal?.process_exited!==true || terminal.output_drained!==true ||
        terminal.completion_recovered || result.compilation_evidence_reused) {
      const evidence=await observeEvidence("abandon",{});
      throw Object.assign(Error("no fresh terminal receipt"),{evidence,execution:result});
    }
    packet=await observeEvidence("advance",{});
  }
  if (packet && buildEvidence) packet.build=buildEvidence;
  if (!packet || packet.status!==FeatureStatus.Verified)
    throw Object.assign(Error("workload not verified: "+(packet?.status??"missing native evidence")),{evidence:packet});
  return packet;
}});
