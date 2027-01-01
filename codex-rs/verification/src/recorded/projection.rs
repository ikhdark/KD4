//! Page the normalized facts independently. Never send all command arguments,
//! thread histories or failure rankings merely to show a coverage summary.
use super::*;

fn analysis(population: &Value) -> (Value, serde_json::Map<String, Value>) {
    let mut analysis = crate::attribution::analyze(population);
    let mut pages = serde_json::Map::new();
    for section in ["performance", "failures"] {
        if let Some(fields) = analysis[section].as_object_mut() {
            for (key, value) in fields {
                if let Some(rows) = value.as_array() {
                    let count = rows.len();
                    let name = format!("{section}/{key}");
                    let reference = json!({"section":name,"count":count});
                    pages.insert(name, std::mem::replace(value, reference));
                }
            }
        }
    }
    (analysis, pages)
}

impl Query {
    pub fn project(&self, mut scan: Scan) -> Result<Value, String> {
        if self.selection.is_some() {
            return Ok(json!({"pins":scan.pins,"selected":scan.population["selected"]}));
        }
        let limit = self.limit.unwrap_or(32).min(1000);
        if limit == 0 {
            return Err("limit must be positive".into());
        }
        let (analysis, mut sections) = analysis(&scan.population);
        let mut turns = Vec::new();
        let mut workers = Vec::new();
        for thread in scan.population["threads"]
            .as_array_mut()
            .ok_or("missing threads")?
        {
            for (name, subset) in [("turns", &mut turns), ("workers", &mut workers)] {
                if let Value::Object(records) = thread[name].take() {
                    thread[name] = records.len().into();
                    for (id, value) in records {
                        subset.push(json!({"thread":thread["thread"],"source":thread["source"],"id":id,"facts":value}));
                    }
                }
            }
        }
        sections.insert("turns".into(), Value::Array(turns));
        sections.insert("workers".into(), Value::Array(workers));
        let facts = scan.population["counts"].take();
        let journal = scan.population["journal"].take();
        if let Value::Object(fields) = scan.population {
            sections.extend(fields);
        }
        let counts: serde_json::Map<_, _> = sections
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), v.as_array()?.len().into())))
            .collect();
        let section = self.section.as_deref().unwrap_or("gaps");
        let all = sections
            .get_mut(section)
            .and_then(Value::as_array_mut)
            .ok_or_else(|| {
                let names = counts.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
                format!("unknown population section {section:?}; sections: {names}")
            })?;
        if self.offset > all.len() {
            return Err("offset exceeds section".into());
        }
        let mut rows = Vec::new();
        let mut bytes = 0;
        for row in all.iter_mut().skip(self.offset).take(limit) {
            if section == "commands"
                && let Some(args) = row.as_object_mut().and_then(|o| o.remove("args"))
            {
                row["argc"] = json!(args.as_array().map(Vec::len));
                row["args_sha256"] = hex::encode(Sha256::digest(args.to_string())).into();
            }
            let size = serde_json::to_vec(row).map_err(|e| e.to_string())?.len();
            if bytes + size > 64 * 1024 && !rows.is_empty() {
                break;
            }
            if size > 64 * 1024 {
                return Err(format!(
                    "oversized row at offset {}; select its source {} line {} directly",
                    self.offset, row["source"], row["line"]
                ));
            }
            bytes += size;
            rows.push(row.take());
        }
        let end = self.offset + rows.len();
        Ok(
            json!({"pins":scan.pins,"counts":counts,"facts":facts,"journal":journal,"section":section,"offset":self.offset,
            "rows":rows,"next_offset":(end<all.len()).then_some(end),"complete":self.offset==0 && end==all.len(),
            "analysis":analysis,"basis":"historical observations, never command authority or verification of a new build"}),
        )
    }
}
