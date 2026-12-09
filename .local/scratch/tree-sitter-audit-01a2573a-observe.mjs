await tools.declare_turn_scope({
  case_scope:[],
  qualification_intent:"verification",
  affected_dependencies:["audit_sample.rs","audit_secondary.py"],
  unresolved_user_decisions:[]
});
const bash = "C:/Users/kuh/scoop/apps/git/current/bin/bash.exe";
for (const source of [
  { path:"audit_sample.rs", command:"apply_patch", name:"native_source_value", code:"pub fn native_source_value() -> u32 { 42 }" },
  { path:"audit_secondary.py", command:"cd . && apply_patch", name:"native_secondary", code:"def native_secondary():\n    return 42" }
]) {
  const body = source.code.split("\n").map(part => "+" + part).join("\n");
  const patch = "*** Begin Patch\n*** Add File: " + source.path + "\n" + body + "\n*** End Patch";
  const script = source.command + " <<'END_PATCH'\n" + patch + "\nEND_PATCH";
  const applied = await tools.exec_command({program:bash,args:["-c",script]});
  text({path:source.path,status:applied.exit_code,output:applied.output,environment:applied.environment_receipt});
  if (applied.exit_code === 0) {
    const read = await tools.read_file({path:source.path,selectors:[{kind:"symbol",name:source.name}]});
    text({path:source.path,status:read.selection_status,results:read.results});
  }
}
