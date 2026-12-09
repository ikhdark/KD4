const read = (path) => tools.read_file({path});
const jobs = [
  ["unsupported", () => read("opaque.dat")],
  ["failed_fanout", () => tools.send_message({targets:["missing-offline-audit-agent"],message:"Offline graph observation."})],
  ["ordinary_read", () => read("note.txt")],
  ["absence_observation", () => read("absent.txt")],
  ["domain_status", () => ({status:"failed", label:"domain record"})],
  ["explicit_accept", () => read("opaque.dat"), (value) => value?.read_mode === "unsupported_text"],
];
const nodes = jobs.flatMap(([id, run, accept]) => [
  {id, run, accept}, {id:id+"_consumer", deps:[id], run:() => "consumer reached"},
]);
let receipt;
try { receipt = await run_graph(nodes); }
catch (error) { if (!error.results) throw error; receipt = error.results; }
text(Object.fromEntries(jobs.map(([id]) => {
  const producer = receipt[id], consumer = receipt[id+"_consumer"], value = producer.value;
  return [id, {
    producer:producer.status, consumer:consumer.status, used:consumer.value,
    read_mode:value?.read_mode, selection_status:value?.selection_status,
    file_complete:value?.file_complete, result_status:value?.status,
    failed_targets:value?.failed_targets, reason:producer.reason?.message ?? producer.reason,
  }];
})));
