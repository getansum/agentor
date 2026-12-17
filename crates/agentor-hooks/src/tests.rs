use std::error::Error;

use crate::{
    DuplicateHookId, Event, EventOrigin, HookAction, HookDefinition, HookId, HookRegistry,
    Observation, ProjectPath, RestrictionDecision, SelectedObserver, WriteScope,
};

type TestResult = Result<(), Box<dyn Error>>;

fn hook(id: &str, priority: i32, action: HookAction) -> Result<HookDefinition, Box<dyn Error>> {
    Ok(HookDefinition {
        id: HookId::new(id)?,
        priority,
        action,
    })
}

fn observer_ids<'a>(observers: &[SelectedObserver<'a>]) -> Vec<&'a str> {
    observers
        .iter()
        .map(|observer| observer.definition().id.as_str())
        .collect()
}

#[test]
fn sorts_observers_by_priority_then_id_independently_of_input_order() -> TestResult {
    let definitions = [
        hook("z", 0, HookAction::Observe(Observation::TaskFinished))?,
        hook("a", 0, HookAction::Observe(Observation::TaskFinished))?,
        hook("b", -1, HookAction::Observe(Observation::TaskFinished))?,
        hook(
            "write-only",
            -2,
            HookAction::Observe(Observation::AfterWrite(WriteScope::Any)),
        )?,
    ];
    let origin = EventOrigin::default();
    for registry in [
        HookRegistry::new(definitions.clone())?,
        HookRegistry::new(definitions.into_iter().rev())?,
    ] {
        let selection = registry.evaluate(&Event::TaskFinished, &origin);
        assert_eq!(observer_ids(&selection.observers), ["b", "a", "z"]);
        assert_eq!(selection.decision, RestrictionDecision::NoObjection);
    }
    Ok(())
}

#[test]
fn rejects_duplicate_ids_across_different_actions_and_priorities() -> TestResult {
    let duplicate = HookId::new("reused")?;
    let result = HookRegistry::new([
        hook("reused", 0, HookAction::Observe(Observation::TaskFinished))?,
        hook(
            "reused",
            -1,
            HookAction::DenyWrite {
                scope: WriteScope::Any,
                reason: "read only".into(),
            },
        )?,
    ]);
    assert_eq!(result.err(), Some(DuplicateHookId { id: duplicate }));
    Ok(())
}

#[test]
fn checks_restrictions_before_write_and_matches_path_components() -> TestResult {
    let scope = WriteScope::Under(ProjectPath::new("generated")?);
    let registry = HookRegistry::new([
        hook(
            "z",
            0,
            HookAction::DenyWrite {
                scope: scope.clone(),
                reason: "generated artifacts".into(),
            },
        )?,
        hook(
            "a",
            0,
            HookAction::DenyWrite {
                scope: scope.clone(),
                reason: "use the generator".into(),
            },
        )?,
        hook(
            "before",
            0,
            HookAction::Observe(Observation::BeforeWrite(scope.clone())),
        )?,
        hook(
            "after",
            0,
            HookAction::Observe(Observation::AfterWrite(scope)),
        )?,
    ])?;
    let origin = EventOrigin::default();
    for path in ["generated", "./generated//./code.rs"] {
        let path = ProjectPath::new(path)?;
        let selection = registry.evaluate(&Event::BeforeWrite(path.clone()), &origin);
        assert_eq!(observer_ids(&selection.observers), ["before"]);
        let RestrictionDecision::Denied(restrictions) = selection.decision else {
            panic!("expected both matching restrictions");
        };
        assert_eq!(
            restrictions
                .iter()
                .map(|rule| (rule.definition.id.as_str(), rule.reason))
                .collect::<Vec<_>>(),
            [("a", "use the generator"), ("z", "generated artifacts")],
        );

        let after = registry.evaluate(&Event::AfterWrite(path), &origin);
        assert_eq!(observer_ids(&after.observers), ["after"]);
        assert_eq!(after.decision, RestrictionDecision::NoObjection);
    }
    let unrelated = Event::BeforeWrite(ProjectPath::new("generated-sibling/code.rs")?);
    let selection = registry.evaluate(&unrelated, &origin);
    assert!(selection.observers.is_empty());
    assert_eq!(selection.decision, RestrictionDecision::NoObjection);
    Ok(())
}

#[test]
fn suppresses_direct_and_indirect_recursion_but_still_checks_restrictions() -> TestResult {
    let registry = HookRegistry::new([
        hook("a", 0, HookAction::Observe(Observation::TaskFinished))?,
        hook("b", 0, HookAction::Observe(Observation::TaskFinished))?,
        hook(
            "protect",
            0,
            HookAction::DenyWrite {
                scope: WriteScope::Any,
                reason: "blocked".into(),
            },
        )?,
    ])?;
    let root = EventOrigin::default();
    let first = registry.evaluate(&Event::TaskFinished, &root);
    let [a, b] = &first.observers[..] else {
        panic!("expected both observers at the root");
    };
    let origin_a = a.child_origin();
    let origin_b = b.child_origin();

    let child = registry.evaluate(&Event::TaskFinished, &origin_a);
    assert_eq!(observer_ids(&child.observers), ["b"]);
    let [b_after_a] = &child.observers[..] else {
        panic!("expected only b in this branch");
    };
    let origin_ab = b_after_a.child_origin();
    assert_eq!(
        origin_ab.observers(),
        [HookId::new("a")?, HookId::new("b")?]
    );
    assert!(
        registry
            .evaluate(&Event::TaskFinished, &origin_ab)
            .observers
            .is_empty()
    );
    assert_eq!(
        observer_ids(&registry.evaluate(&Event::TaskFinished, &origin_b).observers),
        ["a"]
    );
    assert_eq!(
        observer_ids(&registry.evaluate(&Event::TaskFinished, &root).observers),
        ["a", "b"]
    );

    let write = Event::BeforeWrite(ProjectPath::new("source.rs")?);
    assert!(matches!(
        registry.evaluate(&write, &origin_ab).decision,
        RestrictionDecision::Denied(_)
    ));
    Ok(())
}

#[test]
fn rejects_malformed_ids_and_paths() {
    for id in ["", "two words", "new\nline", "nul\0"] {
        assert!(HookId::new(id).is_err(), "{id:?}");
    }
    for path in ["", ".", "../outside", "generated/../source.rs", "/outside"] {
        assert!(ProjectPath::new(path).is_err(), "{path:?}");
    }
    #[cfg(windows)]
    for path in [r"C:relative", r"C:\absolute", r"\\host\share\file"] {
        assert!(ProjectPath::new(path).is_err(), "{path:?}");
    }
}
