//! Maps engine observations to the three public verification layers.
use layerfs_home::reply::events::Events;
use layerfs_persistence::diagnostic::{Observation, Outcome, Phase, Reach, Update};
use layerfs_protocol::sdk::SdkValue;

const LIMIT: usize = 64;

#[derive(Default)]
struct Layer {
    started: bool,
    completed: bool,
    reason: Option<&'static str>,
    failures: u64,
}

#[derive(Default)]
pub(super) struct Report {
    layers: [Layer; 3],
    problems: Vec<(Observation, Option<Reach>)>,
    objects: u64,
    trees: u64,
    heads: u64,
}

fn index(phase: Phase) -> usize {
    match phase {
        Phase::Physical => 0,
        Phase::Structural => 1,
        Phase::Content => 2,
    }
}

fn name(i: usize) -> &'static str {
    ["physical", "structural", "content"][i]
}

fn layer(check: &str) -> usize {
    if check.starts_with("store.database.structure")
        || check.starts_with("store.database.foreign_keys")
        || check.starts_with("store.database.relations")
    {
        return 0;
    }
    if check.starts_with("store.objects")
        || check.starts_with("store.packs")
        || check.starts_with("store.namespace")
        || check.starts_with("store.advisory")
        || check.starts_with("store.catalog.chain")
        || check == "project.data"
    {
        return 2;
    }
    1
}

impl Report {
    pub fn observe(&mut self, observation: Observation, events: &mut Events<'_>) {
        match observation.update.clone() {
            Some(Update::Start(phase)) => {
                let i = index(phase);
                self.layers[i].started = true;
                events.phase(name(i), Some(0), (i != 2).then_some(1), vec![]);
            }
            Some(Update::End(phase)) => {
                let i = index(phase);
                self.layers[i].completed = true;
                let total = if i == 2 {
                    as_int(self.objects)
                } else {
                    Some(1)
                };
                events.phase(name(i), total, total, vec![]);
            }
            Some(Update::Objects(objects)) => {
                self.objects = objects;
                events.phase("content", as_int(objects), None, vec![]);
            }
            Some(Update::Trees(trees)) => self.trees = trees,
            Some(Update::Scanned { objects, trees }) => {
                if self.objects != objects || self.trees != trees {
                    events.phase("content", as_int(objects), None, vec![]);
                }
                self.objects = objects;
                self.trees = trees;
            }
            Some(Update::Heads(heads)) => self.heads = heads,
            Some(Update::Reach(reach)) => {
                for (problem, attribution) in &mut self.problems {
                    if problem.object == observation.object {
                        *attribution = Some(reach.clone());
                    }
                }
            }
            None => self.finding(observation),
        }
    }

    fn finding(&mut self, observation: Observation) {
        let i = layer(observation.id);
        let layer = &mut self.layers[i];
        let unavailable = if observation.id == "store.database.relations.amcheck" {
            "amcheck_unavailable"
        } else {
            "unavailable"
        };
        let outcome = if observation.id.starts_with("store.connection.")
            && observation.id != "store.connection.identity"
            && observation.outcome == Outcome::Fail
        {
            Outcome::Unknown
        } else {
            observation.outcome
        };
        if observation.id == "store.connection.tls" {
            return;
        }
        match outcome {
            Outcome::Fail if !observation.id.ends_with(".summary") => {
                layer.failures += 1;
                if self.problems.len() < LIMIT {
                    self.problems.push((observation, None));
                }
            }
            Outcome::Unknown => {
                layer.reason.get_or_insert(unavailable);
            }
            _ => {}
        }
    }

    pub fn unavailable(&mut self, reason: &'static str) {
        if let Some(layer) = self.layers.iter_mut().rev().find(|layer| layer.started) {
            layer.reason.get_or_insert(reason);
        } else {
            self.layers[1].reason.get_or_insert(reason);
        }
    }

    pub fn answer(
        mut self,
        store: &str,
        project: Option<&str>,
        engine: &str,
        cancelled: bool,
    ) -> SdkValue {
        let problems_count = self.layers.iter().map(|layer| layer.failures).sum();
        let mut coverage = true;
        let layers = self
            .layers
            .iter_mut()
            .enumerate()
            .map(|(i, layer)| {
                let excluded = i == 0 && project.is_some();
                let (status, reason) = if excluded {
                    ("not_checked", Some("project_scope"))
                } else if !layer.completed && cancelled {
                    ("not_checked", Some("cancelled"))
                } else if layer.failures != 0 {
                    ("error", None)
                } else if let Some(reason) = layer.reason {
                    ("not_checked", Some(reason))
                } else if layer.completed {
                    ("ok", None)
                } else {
                    (
                        "not_checked",
                        Some(if layer.started {
                            "unavailable"
                        } else {
                            "blocked"
                        }),
                    )
                };
                coverage &= excluded || status == "ok";
                let mut fields = vec![
                    ("layer", SdkValue::text(name(i))),
                    ("status", SdkValue::text(status)),
                ];
                if let Some(reason) = reason {
                    fields.push(("reason", SdkValue::text(reason)));
                }
                if layer.failures != 0 {
                    fields.push(("problems", count(layer.failures)));
                }
                layerfs_home::reply::values::map_of(fields)
            })
            .collect();
        let status = if problems_count != 0 {
            "error"
        } else if coverage {
            "ok"
        } else {
            "not_checked"
        };
        let problems = self
            .problems
            .into_iter()
            .map(|(problem, reach)| {
                let label = name(layer(problem.id));
                super::reach::fields(problem, label, store, reach.as_ref())
            })
            .collect();
        let mut fields = vec![
            ("store", SdkValue::text(store)),
            ("engine", SdkValue::text(engine)),
            ("status", SdkValue::text(status)),
            (
                "scanned",
                SdkValue::map([
                    ("objects", count(self.objects)),
                    ("trees", count(self.trees)),
                    ("heads", count(self.heads)),
                ]),
            ),
            ("layers", SdkValue::List(layers)),
            ("problems", SdkValue::List(problems)),
            ("problems_count", count(problems_count)),
        ];
        if let Some(project) = project {
            fields.push(("project", SdkValue::text(format!("{store}/{project}"))));
        }
        layerfs_home::reply::values::map_of(fields)
    }
}

fn as_int(value: u64) -> Option<i64> {
    Some(i64::try_from(value).unwrap_or(i64::MAX))
}

pub(super) fn count(value: u64) -> SdkValue {
    SdkValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}
