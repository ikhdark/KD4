//! Owns the group counts and measure statistics of a query result.

use std::collections::BTreeMap;

use serde_json::Value;
use serde_json::json;

use super::Fields;
use super::Result;
use super::err;
use super::projection::finite_number;

#[derive(Default)]
struct Group {
    count: usize,
    samples: BTreeMap<String, Vec<f64>>,
}
impl Group {
    fn finish(self, key: String) -> Result<Value> {
        let mut stats = json!({});
        for (name, mut a) in self.samples {
            a.sort_unstable_by(f64::total_cmp);
            let n = a.len();
            let sum = a.iter().sum::<f64>();
            if !sum.is_finite() {
                return Err("sum overflow".into());
            }
            let q = |p: usize| a.get((n * p).div_ceil(100).checked_sub(1)?);
            stats[name] = json!({"numeric":n,"missing_or_nonnumeric":self.count-n,"sum":(n>0).then_some(sum),
                "min":a.first(),"max":a.last(),"p50":q(50),"p90":q(90),"p99":q(99)});
        }
        Ok(
            json!({"key":serde_json::from_str::<Value>(&key).map_err(err)?,"count":self.count,"stats":stats}),
        )
    }
}

#[derive(Default)]
pub(super) struct Groups {
    groups: BTreeMap<String, Group>,
    samples: usize,
}

impl Groups {
    pub(super) fn add(&mut self, by: &[String], measures: &[String], fields: &Fields) -> Result<()> {
        let key = json!(by.iter().map(|k| &fields[k]).collect::<Vec<_>>()).to_string();
        if key.len() > 1024 || self.groups.len() >= 1024 && !self.groups.contains_key(&key) {
            return Err("group budget exceeded".into());
        }
        let group = self.groups.entry(key).or_default();
        group.count += 1;
        for alias in measures {
            let v = group.samples.entry(alias.clone()).or_default();
            if let Some(x) = finite_number(&fields[alias])
            {
                self.samples += 1;
                if self.samples > 1_000_000 {
                    return Err("quantile sample limit".into());
                }
                v.push(x);
            }
        }
        Ok(())
    }

    pub(super) fn finish(self) -> Result<Vec<Value>> {
        self.groups
            .into_iter()
            .map(|(k, g)| g.finish(k))
            .collect::<Result<Vec<_>>>()
    }
}
