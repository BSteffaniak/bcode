use super::*;

#[test]
fn receipts_are_complete_ordered_and_split_by_phase() {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let mut pack = planned("1\n2\n/tmp/a\nlater /tmp/a/b".lines(), id.clone(), "test").unwrap();
    assert_eq!(
        names(&pack.parts).unwrap()[0],
        format!("packs/v2/blobs/{id}/0001.tar.zst")
    );
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    for bad in [
        format!("1 7 {a}"),
        format!("1 7 {a}\n1 3 {b}"),
        format!("1 7 {a}\n2 3 wrong"),
    ] {
        assert!(receipts(&mut pack.clone(), &format!("{MARK}\n{bad}")).is_err());
    }
    receipts(&mut pack, &format!("{MARK}\n0001 7 {a}\n0002 3 {b}")).unwrap();
    validate(&pack).unwrap();
    assert_eq!(pack.checksums, [a, b]);
    assert_eq!((pack.bytes, pack.later.as_ref().unwrap().bytes), (7, 3));
    pack.checksums.clear();
    assert!(validate(&pack).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn two_layers_share_one_arrival_and_corruption_keeps_live_files_intact() {
    use crate::config::LayerConfig;
    use std::{
        collections::BTreeMap,
        fs,
        io::Write as _,
        process::{Command, Stdio},
    };
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let home = base.join("ho me");
    fs::create_dir(&home).unwrap();
    let run = |script: &str, input: &str, success: bool| {
        let mut child = Command::new("bash")
            .args(["-c", script])
            .env("HOME", &home)
            .env_remove("XDG_STATE_HOME")
            .current_dir(&home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.success(),
            success,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    if answer(&run(&system_script(), "", true))
        .unwrap()
        .trim()
        .is_empty()
    {
        return;
    }
    let mut input = String::from("2\n");
    for name in ["one", "two"] {
        let config = LayerConfig {
            run: Some("true".into()),
            keeps: vec![name.into()],
            later: vec![format!("{name}/cache")],
            ..LayerConfig::default()
        };
        let layers = crate::layers::resolve(
            &BTreeMap::from([(name.to_owned(), config)]),
            &[name.to_owned()],
        )
        .unwrap();
        let dir = home.join(name);
        fs::create_dir_all(dir.join("cache")).unwrap();
        fs::write(dir.join("now"), name).unwrap();
        fs::write(dir.join("cache/after"), name).unwrap();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let inventory = run(&plan_script(&layers[0], &id).unwrap(), "", true);
        let mut pack = planned(
            answer(&inventory).unwrap().trim().lines().skip(1),
            id.clone(),
            "test",
        )
        .unwrap();
        let links: Vec<_> = (0..pack.parts.count)
            .map(|i| format!("file://{}/{name}-{i}", base.display()))
            .collect();
        receipts(&mut pack, &run(&send(&id), &lines(&links), true)).unwrap();
        append(&mut input, &pack, &links, None).unwrap();
        fs::write(dir.join("now"), "live").unwrap();
        fs::remove_dir_all(dir.join("cache")).unwrap();
    }
    let blob = base.join("two-0");
    let good = fs::read(&blob).unwrap();
    fs::write(&blob, fs::read(base.join("one-0")).unwrap()).unwrap();
    run(&receive(), &input, false);
    assert_eq!(fs::read_to_string(home.join("one/now")).unwrap(), "live");
    fs::write(blob, good).unwrap();
    run(&receive(), &input, true);
    run(&arrived(), "", true);
    for name in ["one", "two"] {
        for path in ["now", "cache/after"] {
            assert_eq!(
                fs::read_to_string(home.join(name).join(path)).unwrap(),
                name
            );
        }
    }
}
