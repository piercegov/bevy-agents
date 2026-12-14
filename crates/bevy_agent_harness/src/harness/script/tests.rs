use super::{Line, ScriptAppExt, plugin, result, run, step};
use crate::testing::TestApp;
use bevy::prelude::*;
use bevy::remote::RemotePlugin;
use serde_json::{Value, json};

#[derive(Component, Reflect)]
#[reflect(Component)]
struct Health {
    hp: i32,
}

#[derive(Resource, Reflect, Default)]
#[reflect(Resource)]
struct Clock {
    ticks: u32,
    hour: u32,
}

fn play(
    time: Res<Time>,
    mut clock: ResMut<Clock>,
    keys: Res<ButtonInput<KeyCode>>,
    mut actors: Query<&mut Health>,
) {
    if !time.delta().is_zero() {
        clock.ticks += 1;
        if keys.just_pressed(KeyCode::Space) {
            for mut hp in &mut actors {
                hp.hp -= 10;
            }
        }
    }
}

fn scene() -> TestApp {
    let mut app = TestApp::new();
    app.with_app(|app| {
        // TestApp already installs input and diagnostics.
        app.register_script_command("damage", |world, args| {
            let (who, amount): (Entity, i32) = serde_json::from_value(args)?;
            let mut hp = world
                .get_mut::<Health>(who)
                .ok_or_else(|| anyhow::anyhow!("missing Health"))?;
            hp.hp -= amount;
            Ok(json!(hp.hp))
        })
        .add_plugins((RemotePlugin::default(), step::plugin, plugin))
        .register_type::<Clock>()
        .init_resource::<Clock>()
        .register_type::<Health>()
        .register_type::<Transform>()
        .add_systems(Update, play);
    });
    app.spawn((Name::new("Hero"), Transform::default()));
    for (i, x) in [8., 2.].into_iter().enumerate() {
        app.spawn((
            Name::new(format!("Dummy {i}")),
            Health { hp: 50 },
            Transform::from_xyz(x, 0., 0.),
        ));
    }
    app.advance(2);
    app
}

fn start(app: &mut TestApp, text: &str) -> Value {
    let lines = text
        .lines()
        .enumerate()
        .map(|(i, s)| Line {
            file: "scene.ba".into(),
            line: i + 1,
            command: s.trim().into(),
        })
        .collect::<Vec<_>>();
    run(
        In(Some(json!({"lines":lines,"cwd":".","timeout":10}))),
        app.world_mut(),
    )
    .unwrap()
}

fn finish(app: &mut TestApp, id: &Value) -> Option<Value> {
    result(In(Some(id.clone())), app.world_mut()).unwrap()
}

#[test]
fn query_branch_plugin_and_reset_across_runs_in_one_frame() {
    let mut app = scene();
    let report = start(
        &mut app,
        r#"setup stage(target, distance)
        set @Hero.Transform.translation = $target.Transform.translation + [$distance, 0, 0]
        do damage [$target, 7]
        assert $result == 43
    end
    let dummy = nearest(Health, @Hero)
    assert $dummy == named("Dummy 1")
    assert nearest(Health, [9, 0]) == named("Dummy 0")
    checkpoint saved Clock, $dummy.Health, @Hero.Transform
    set Clock.hour = 14
    call stage($dummy, 3)
    assert @Hero.Transform.translation.x == 5
    for actor in all(Health, Transform)
        if $actor == $dummy
            assert $actor.Health.hp == 43
        else
            assert $actor.Health.hp == 50
        end
    end
    assert Clock.hour == 14"#,
    );
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["checks"], 7);
    assert_eq!(report["start_frame"], report["frame"]);
    let reset = start(
        &mut app,
        "reset saved\nassert Clock.hour == 0\nassert @Hero.Transform.translation[0] == 0\nlet target = nearest(Health, @Hero)\nassert $target.Health.hp == 50",
    );
    assert_eq!(reset["ok"], true, "{reset}");
}

#[test]
fn queue_and_exact_steps_do_not_depend_on_when_the_client_polls() {
    let mut app = scene();
    let id = start(
        &mut app,
        "pause\nlet before = Clock.ticks\nqueue space\nstep 120\nassert Clock.ticks == $before + 120\nlet target = nearest(Health, @Hero)\nassert $target.Health.hp == 40\nstep 2\nassert Clock.ticks == $before + 122",
    );
    assert!(id["id"].is_number(), "{id}");
    let frame = app.frame();
    app.advance(119);
    assert!(finish(&mut app, &id).is_none());
    app.advance(15);
    let report = finish(&mut app, &id).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["outputs"][0]["frame"], frame + 120);
    assert_eq!(report["frame"], frame + 122);
    assert_eq!(finish(&mut app, &id).unwrap(), report);
    assert!(app.resource::<Time<Virtual>>().is_paused());
}

#[test]
fn wait_samples_each_update_and_timeout_preserves_the_last_value() {
    let mut app = scene();
    let id = start(
        &mut app,
        "let want = Clock.ticks + 2\nwait until Clock.ticks == $want within 2\npause\nwait until Clock.hour > 5 within 3\nset Clock.hour = 8",
    );
    assert!(id["id"].is_number(), "{id}");
    let frame = app.frame();
    app.advance(5);
    let report = finish(&mut app, &id).unwrap();
    assert_eq!(report["ok"], false, "{report}");
    assert_eq!(report["checks"], 1);
    assert_eq!(report["line"], 4);
    assert_eq!(report["frame"], frame + 5);
    assert_eq!(report["actual"], 0);
    assert_eq!(report["expected"], 5);
    assert_eq!(app.resource::<Clock>().hour, 0);
}

#[test]
fn preflight_and_runtime_failures_are_located_and_fail_fast() {
    let mut app = scene();
    for invalid in [
        "call absent()",
        "if true",
        "do unknown",
        "end",
        "set Clock.hour = [",
        "step 1 junk",
    ] {
        let failure = start(&mut app, &format!("set Clock.hour = 12\n{invalid}"));
        assert_eq!(failure["line"], 2, "{failure}");
        assert_eq!(failure["file"], "scene.ba");
        assert_eq!(app.resource::<Clock>().hour, 0);
    }
    let report = start(
        &mut app,
        "set Clock.hour = 12\nassert Clock.hour == 3\nset Clock.hour = 7",
    );
    assert_eq!(report["actual"], 12, "{report}");
    assert_eq!(report["expected"], 3);
    assert_eq!(app.resource::<Clock>().hour, 12);
    let recursive = start(&mut app, "setup again()\ncall again()\nend\ncall again()");
    assert!(recursive["error"].as_str().unwrap().contains("depth"));
}

#[test]
fn stale_checkpoint_never_retargets_a_replacement_or_partially_resets_on_missing_entity() {
    let mut app = scene();
    assert_eq!(
        start(
            &mut app,
            "checkpoint first Clock, @Hero.Transform\nset Clock.hour = 2"
        )["ok"],
        true
    );
    let old = app.find_by_name("Hero").unwrap();
    app.world_mut().despawn(old);
    app.spawn((Name::new("Hero"), Transform::from_xyz(4., 0., 0.)));
    let failure = start(&mut app, "reset first");
    assert_eq!(failure["ok"], false, "{failure}");
    assert_eq!(app.resource::<Clock>().hour, 2);
    app.spawn(Name::new("Hero"));
    let duplicate = start(&mut app, "print @Hero");
    assert!(duplicate["error"].as_str().unwrap().contains("ambiguous"));
}

#[test]
fn step_until_stops_on_the_matching_tick_and_accepts_late_spawns() {
    let mut app = scene();
    let id = start(
        &mut app,
        "pause\nassert exists(@Late) == false\nwait until @Late.Health.hp == 10 within 3\nlet want = Clock.ticks + 3\nstep until Clock.ticks >= $want within 20\nassert Clock.ticks == $want",
    );
    assert!(id["id"].is_number(), "{id}");
    let frame = app.frame();
    app.advance(1);
    app.spawn((Name::new("Late"), Health { hp: 10 }));
    app.advance(10);
    let report = finish(&mut app, &id).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["frame"], frame + 5);
    assert!(app.resource::<Time<Virtual>>().is_paused());
}

#[test]
fn variables_objects_and_nested_loops_use_local_bindings() {
    let mut app = scene();
    let report = start(
        &mut app,
        r#"param count = 2
    let actors = all(Health)
    let args = {"who": $actors[0], "hit": 1+2*3}
    let amount = 3
    for amount in range($count)
        for i in range(2)
            do damage [$args["who"], $args["hit"]]
        end
    end
    assert $amount == 3
    assert $actors[0].Health.hp == 22
    insert @Hero.Health = {"hp": 10}
    assert @Hero.Health.hp == 10
    assert 9007199254740993 != 9007199254740992"#,
    );
    assert_eq!(report["ok"], true, "{report}");
}

#[test]
fn failure_releases_held_input_and_does_not_replay_it() {
    let mut app = scene();
    let id = start(&mut app, "let key = \"d\"\nkey --down $key\nassert false");
    app.advance(1);
    assert!(
        app.resource::<ButtonInput<KeyCode>>()
            .pressed(KeyCode::KeyD)
    );
    assert_eq!(finish(&mut app, &id).unwrap()["ok"], false);
    app.advance(1);
    assert!(
        !app.resource::<ButtonInput<KeyCode>>()
            .pressed(KeyCode::KeyD)
    );
}

#[test]
fn vector_comparisons_and_invalid_ordering_keep_typed_values() {
    let mut app = scene();
    let report = start(
        &mut app,
        "assert @Hero.Transform.translation == [0, 0, 0]\nassert Clock.hour < \"noon\"",
    );
    assert_eq!(report["checks"], 1, "{report}");
    assert_eq!(report["line"], 2);
    assert_eq!(report["actual"], 0);
    assert_eq!(report["expected"], "noon");
    assert!(report["comparison_error"].is_string());
}

#[test]
fn expired_wall_budget_cancels_remaining_steps_and_returns_the_last_sample() {
    let mut app = scene();
    let id = start(
        &mut app,
        "pause\nstep until Clock.hour == 9 within 1000\nset Clock.hour = 20",
    );
    app.world_mut()
        .resource_mut::<super::Jobs>()
        .active
        .as_mut()
        .unwrap()
        .timeout = std::time::Duration::ZERO;
    app.advance(1);
    let report = finish(&mut app, &id).unwrap();
    assert_eq!(report["ok"], false, "{report}");
    assert_eq!(report["line"], 2);
    assert_eq!(report["actual"], 0);
    assert_eq!(report["expected"], 9);
    assert_eq!(app.resource::<step::Stepper>().remaining, 0);
    assert_eq!(app.resource::<Clock>().hour, 0);
}
