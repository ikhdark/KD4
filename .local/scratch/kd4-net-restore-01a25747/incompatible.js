const VARIANT = "incompatible";
const file = await tools.read_file({path:"lib.rs",selectors:[{kind:"lines",start:1,end:9}]});
const here = file.path.slice(0, file.path.lastIndexOf("\\"));
await tools.declare_turn_scope({case_scope:[],qualification_intent:"none",affected_dependencies:[file.path],unresolved_user_decisions:[]});
const env={GIT_DIR:here+"\\.git",GIT_WORK_TREE:here,GIT_CONFIG_NOSYSTEM:"1",GIT_CONFIG_GLOBAL:"NUL"};
const git=async (...args)=>(await run_command({program:"git",args:["-c","core.hooksPath=NUL",...args],workdir:here,env})).output.trim();
await git("init","--quiet");
await git("add","--","Cargo.toml","lib.rs");
await git("-c","user.name=KDR Fixture","-c","user.email=fixture@example.invalid","commit","--quiet","--no-gpg-sign","-m","Disposable replay preimage");
text({baseline:await git("rev-parse","HEAD"),path:file.path,admitted:file.source_sha256});
const rewrite=async (label,path,oldBody,newBody)=>{
 const prior=await tools.read_file({path});
 const patch=["*** Begin Patch","*** Update File: "+path,"@@ codex-replace 1 sha256:"+prior.source_sha256,"-"+JSON.stringify(oldBody),"+"+JSON.stringify(newBody),"*** End Patch"].join("\n");
 const changed=await tools.apply_patch(patch);
 text({label,success:changed.success,outcome:changed.outcome,diagnostic:changed.text});
};
const method="    pub fn lookup(&self, key: u32) -> u32 { key + 1 }\n";
await rewrite("remove-interface","lib.rs",method,"");
if (VARIANT === "restored") {
 await rewrite("restore-with-body-change","lib.rs","impl Reader {\n}\n\npub fn tally() -> u32 {\n    41","impl Reader {\n"+method+"}\n\npub fn tally() -> u32 {\n    42");
} else {
 await rewrite("incompatible-replacement","lib.rs","impl Reader {\n}\n","impl Reader {\n    pub fn lookup(&self, key: u64) -> u64 { key + 1 }\n}\n");
}
const final=await tools.read_file({path:"lib.rs"});
text({variant:VARIANT,final:final.source_sha256,source:final.results?.map(x=>x.text)});
