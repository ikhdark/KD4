await tools.declare_turn_scope({case_scope:[],qualification_intent:"none",affected_dependencies:[],unresolved_user_decisions:[]});
const outcome = await run_command({program:"powershell.exe",args:["-NoProfile","-NonInteractive","-File","observe-cursors.ps1","-Codex","C:/Users/kuh/Desktop/KDR/.local/scratch/kd4-full-01a25596-final/codex.exe"]});
text(outcome.output);
