const loc = await tools.read_file({path:"conflict-01.txt",selectors:[{kind:"lines",start:1,end:1}]});
const here = loc.path.slice(0, loc.path.lastIndexOf("\\") + 1);
const targetPaths = ["conflict-01.txt","conflict-02.txt","conflict-03.txt","conflict-04.txt","conflict-05.txt","conflict-06.txt","conflict-07.txt","conflict-08.txt","conflict-09.txt","conflict-10.txt","conflict-11.txt","conflict-12.txt","conflict-13.txt","conflict-14.txt","conflict-15.txt","conflict-16.txt","conflict-17.txt","conflict-18.txt","conflict-19.txt","conflict-20.txt","conflict-21.txt","conflict-22.txt"];
await tools.declare_turn_scope({case_scope:["kd4-audit-full-01a25596"],qualification_intent:"none",affected_dependencies:targetPaths.map(name=>here+name),unresolved_user_decisions:[]});
const zero = "0".repeat(64);
const wrap = (lines) => ["*** Begin Patch", ...lines, "*** End Patch"].join("\n");
const ordinary = name => ["*** Update File: " + name, "@@", "-Not present in the observed row of " + name, "+Unpublished"];
const request = async (label, input) => {
  try {
    const v = await tools.apply_patch(input);
    const result = v?.result ?? v;
    text({label,outcome:result?.outcome,success:result?.success,error:result?.error,text:result?.text?.slice(0,1400),manifest:result?.manifest?.map(x=>({path:x.path,outcome:x.outcome,before:x.before?.state,after:x.after?.state})),failure:result?.tool_failure,retry:result?.retry,conflicts:result?.conflicts?.map(x=>({path:x.path,kind:x.kind}))});
  } catch(error) {
    const v = error.tool_failure;
    text({label,message:String(error).slice(0,1800),failure:v?.code,effects:v?.effects,keys:Object.keys(error)});
  }
};
await request("ordinary", wrap(ordinary(targetPaths[0])));
await request("stale range", wrap(["*** Update File: " + targetPaths[0], "@@ codex-range 2:2 sha256:" + zero, "+Unpublished"]));
await request("stale guard", wrap(["*** Guard File: " + targetPaths[1], "*** Expect: sha256:" + zero, ...ordinary(targetPaths[0])]));
await request("batch", wrap(targetPaths.flatMap(ordinary)));
const residue = await Promise.all(targetPaths.map(path => tools.read_file({path})));
text({remainingOriginals:residue.filter((value,i) => value.results?.[0]?.text?.startsWith("Observed row " + (i+1) + "\n")).length});
const original = residue[0];
text({after:original.results?.[0]?.text,source:original.source_sha256});
