use crate::plan::ir::inputs::{InputDelivery, InputName};
use crate::plan::ir::task::{Task, TaskKind};
use crucible_contract::emits::FieldType;
use std::collections::BTreeMap;

pub(crate) fn infer(tasks: &mut [Task]) {
    for task in tasks {
        for (_, reference) in task.inputs.bindings() {
            if !task.depends_on.contains(&reference.task) {
                task.depends_on.push(reference.task.clone());
            }
        }
        if let TaskKind::Block(block) = &mut task.task {
            infer(&mut block.task);
            infer(&mut block.catch);
            infer(&mut block.ensure);
        }
    }
}

pub(crate) fn resolve(tasks: &mut [Task]) {
    use crate::plan::ir::scope::{Scope, lists_of};
    let mut types = BTreeMap::new();
    let mut producers = std::collections::BTreeSet::new();
    {
        let lists = lists_of(tasks);
        for (i, level) in lists.iter().enumerate() {
            let Some(scope) = Scope::new(&lists, i) else {
                continue;
            };
            for task in level.list {
                let mut fields = BTreeMap::new();
                for (name, reference) in task.inputs.bindings() {
                    if let Some(producer) = scope.find(&reference.task)
                        && let Some(crate::plan::ir::Declared::Typed(ty)) =
                            producer.output_field(&reference.field.0)
                    {
                        fields.insert(name.clone(), ty.clone());
                        if let Some(found) = scope.lookup(&reference.task) {
                            producers.insert(lists[found.list].path(&producer.name));
                        }
                    }
                }
                types.insert(level.path(&task.name), fields);
            }
        }
    }
    fn assign(
        tasks: &mut [Task],
        prefix: &str,
        types: &mut BTreeMap<String, BTreeMap<InputName, FieldType>>,
        producers: &std::collections::BTreeSet<String>,
    ) {
        for task in tasks {
            let path = format!("{prefix}{}", task.name);
            task.bounded_outputs = producers.contains(&path);
            if let InputDelivery::Named(named) = &mut task.inputs {
                named.types = types.remove(&path).unwrap_or_default();
            }
            if let TaskKind::Block(block) = &mut task.task {
                let prefix = format!("{path}/");
                assign(&mut block.task, &prefix, types, producers);
                assign(&mut block.catch, &prefix, types, producers);
                assign(&mut block.ensure, &prefix, types, producers);
            }
        }
    }
    assign(tasks, "", &mut types, &producers);
}

pub fn version(tasks: &[Task]) -> u32 {
    if crate::plan::ir::block::every_task(tasks)
        .iter()
        .any(|(_, t)| !t.inputs.is_legacy())
    {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::ir::Plan;
    use serde_json::json;

    fn plan(inputs: serde_json::Value) -> Plan {
        serde_json::from_value(json!({"version":2,"budget":{"usd":1},"task":[
            {"name":"scan","kind":"command","command":"true","emits":{"value":"integer"}},
            {"name":"review","kind":"command","command":"true","inputs":inputs}
        ]}))
        .unwrap()
    }

    #[test]
    fn named_inputs_infer_one_edge_and_resolve_the_declared_type() {
        let mut p = plan(
            json!({"first":{"task":"scan","field":"value"},"second":{"task":"scan","field":"value"}}),
        );
        p.tasks[1].depends_on.push("scan".into());
        let valid = p.validate().unwrap();
        assert_eq!(valid.plan().tasks[1].depends_on, vec!["scan".into()]);
        let crate::plan::ir::inputs::InputDelivery::Named(named) = &valid.plan().tasks[1].inputs
        else {
            panic!()
        };
        assert_eq!(named.types.len(), 2);
        assert!(valid.plan().tasks[0].bounded_outputs);
    }

    #[test]
    fn invalid_fields_cycles_and_v1_named_inputs_are_refused() {
        for inputs in [
            json!({"x":{"task":"scan","field":"missing"}}),
            json!({"x":{"task":"review","field":"value"}}),
            json!({"x":{"task":"absent","field":"value"}}),
        ] {
            assert!(plan(inputs).validate().is_err());
        }
        let mut p = plan(json!({}));
        p.version = 1;
        assert!(p.validate().unwrap_err().to_string().contains("IR v2"));
    }

    #[test]
    fn legacy_plans_lower_to_v2_without_changing_their_resume_digest() {
        let mut p = plan(json!({}));
        p.version = 1;
        p.tasks[1].inputs = Default::default();
        let original = serde_json::to_string(&p).unwrap();
        let expected = crucible_contract::artifact::content_digest(original.as_bytes());
        let valid = p.validate().unwrap();
        assert_eq!(valid.plan().version, 2);
        assert_eq!(serde_json::to_string(&valid.wire_plan()).unwrap(), original);
        assert_eq!(crate::plan::resume::plan_digest(&valid), expected);
    }

    #[test]
    fn named_inputs_refuse_fields_hidden_inside_a_block_result_fold() {
        let plan: Plan = serde_json::from_value(json!({"version":2,"budget":{"usd":1},"task":[
            {"name":"block","kind":"block","result":"inner","task":[{"name":"inner","kind":"command","command":"true","over":["a"],"max_fanout":1,"emits":{"value":"integer"}}]},
            {"name":"read","kind":"command","command":"true","inputs":{"x":{"task":"block","field":"value"}}}
        ]})).unwrap();
        assert!(plan.tasks[0].effective_emits().is_none());
        let error = plan.validate().unwrap_err().to_string();
        assert!(error.contains("typed output field"));
        assert!(!error.contains("did you mean"));
        assert!(error.contains("declared fields: []"));
    }

    fn routed_plan(field: &str) -> Plan {
        serde_json::from_value(json!({"version":2,"budget":{"usd":1},"task":[
            {"name":"scan","kind":"command","command":"true","emits":{"items":"list"}},
            {"name":"gate","kind":"route","needs":"human","depends_on":["scan"],
             "decider":{"kind":"human"},"questions":{
                 "ready":{"type":"noul","instructions":"Ready?"},
                 "selected":{"type":"pick","instructions":"Which?","source":{"task":"scan","field":"items"},"multiple":true}
             }},
            {"name":"read","kind":"command","command":"true","inputs":{"decision":{"task":"gate","field":field}}}
        ]})).unwrap()
    }

    #[test]
    fn named_route_inputs_resolve_answer_and_pick_types_without_serialized_emits() {
        use crate::plan::ir::inputs::InputDelivery;
        use crucible_contract::emits::FieldType;

        for (field, expected) in [("ready", FieldType::Object), ("selected", FieldType::List)] {
            let original = routed_plan(field);
            let wire = serde_json::to_value(&original.tasks[1]).unwrap();
            let validated = original.validate().unwrap();
            let gate = &validated.plan().tasks[1];
            assert!(gate.emits.is_empty());
            assert_eq!(serde_json::to_value(gate).unwrap(), wire);
            let read = &validated.plan().tasks[2];
            assert_eq!(read.depends_on, vec!["gate".into()]);
            let InputDelivery::Named(inputs) = &read.inputs else {
                panic!("named delivery missing");
            };
            assert_eq!(inputs.types.values().collect::<Vec<_>>(), [&expected]);
        }
    }

    #[test]
    fn named_route_inputs_suggest_declared_questions_for_unknown_fields() {
        let error = routed_plan("raedy").validate().unwrap_err().to_string();
        assert!(error.contains("gate.raedy"), "{error}");
        assert!(error.contains("did you mean"), "{error}");
        assert!(error.contains("ready"), "{error}");
        assert!(error.contains("selected"), "{error}");
    }
}
