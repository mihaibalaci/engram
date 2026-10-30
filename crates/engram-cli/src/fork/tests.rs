//! The fork end to end over a fake `projects` tree, with synthetic transcripts only.
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use super::paths::Probe;
use super::testkit::{Fx, SESSION, simple};
use super::*;

struct World {
    _t: tempfile::TempDir,
    repo: PathBuf,
    root: PathBuf,
    project: PathBuf,
    source: PathBuf,
}

fn world(fx: impl FnOnce(&str) -> Fx) -> World {
    let t = tempfile::tempdir().unwrap();
    let base = t.path().canonicalize().unwrap();
    let repo = base.join("repo");
    fs::create_dir(&repo).unwrap();
    let root = base.join("claude").join("projects");
    let project = root.join("-fixture");
    fs::create_dir_all(&project).unwrap();
    let source = project.join(format!("{SESSION}.jsonl"));
    fx(repo.to_str().unwrap()).write(&source);
    World {
        _t: t,
        repo,
        root,
        project,
        source,
    }
}

fn request<'a>(w: &'a World, cands: &'a [String], prompt: &'a str) -> Request<'a> {
    Request {
        root: &w.root,
        candidates: cands,
        source_ref: prompt,
        session: SESSION,
        repo_root: &w.repo,
    }
}

fn cands(w: &World) -> Vec<String> {
    vec![w.source.to_str().unwrap().to_owned()]
}

fn listing(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn refusal(w: &World, c: &[String], prompt: &str) -> String {
    plan(&request(w, c, prompt)).unwrap_err().0
}

#[test]
fn a_fork_before_the_second_prompt_keeps_the_first_turn() {
    let w = world(simple);
    let original = fs::read(&w.source).unwrap();
    let c = cands(&w);
    let p = plan(&request(&w, &c, "FIXTURE-u2")).unwrap();
    assert_eq!(p.old_session, SESSION);
    assert!(paths::is_uuid_shape(&p.new_session) && p.new_session != SESSION);
    assert_eq!(p.counts.chain, 2);
    assert_eq!(p.lines, 3, "the u1 snapshot, u1 and a1");
    assert_eq!(p.mode, "0600");
    assert_eq!(listing(&w.project).len(), 1, "planning writes nothing");

    let r = execute(&p).unwrap();
    assert_eq!(
        fs::read(&w.source).unwrap(),
        original,
        "the original is untouched"
    );
    let fork = fs::read_to_string(&r.plan.fork).unwrap();
    assert_eq!(fork.lines().count(), 3);
    assert!(fork.contains(&p.new_session) && !fork.contains(SESSION));
    assert!(!fork.contains("FIXTURE-u2"));
    assert_eq!(
        fs::metadata(&r.plan.fork).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    assert!(
        Path::new(&r.plan.fork).parent() == Some(w.project.as_path()),
        "beside the original"
    );
    assert_eq!(listing(&w.project).len(), 2);
}

#[test]
fn the_plan_and_result_text_carries_the_label_and_the_limits_and_no_conversation_text() {
    let w = world(simple);
    let c = cands(&w);
    let p = plan(&request(&w, &c, "FIXTURE-u3")).unwrap();
    let text = describe_plan(&p).join("\n");
    assert!(text.contains(crate::rewind::FORK_LABEL), "{text}");
    assert!(text.contains("cannot reconstruct the model's context"));
    assert!(text.contains("opened read-only, never modified"));
    assert!(text.contains(&format!(
        "cd {} && claude --resume {}",
        w.repo.display(),
        p.new_session
    )));
    assert!(text.contains("claude --resume "));
    assert!(!text.contains("FIXTURE first") && !text.contains("FIXTURE reply"));
    let r = execute(&p).unwrap();
    let done = describe_result(&r).join("\n");
    assert!(done.contains(crate::rewind::FORK_LABEL));
    assert!(!done.contains("FIXTURE first"));
}

#[test]
fn a_prompt_that_is_in_no_transcript_is_refused_and_nothing_is_written() {
    let w = world(simple);
    let c = cands(&w);
    let before = listing(&w.project);
    let m = refusal(&w, &c, "FIXTURE-unknown");
    assert!(
        m.contains("no transcript record maps to this prompt"),
        "{m}"
    );
    assert!(m.contains("Nothing was changed"));
    assert_eq!(listing(&w.project), before);
}

#[test]
fn a_record_of_another_session_does_not_match() {
    let w = world(simple);
    let c = cands(&w);
    let mut req = request(&w, &c, "FIXTURE-u2");
    req.session = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    assert!(
        plan(&req)
            .unwrap_err()
            .0
            .contains("no transcript record maps")
    );
}

#[test]
fn the_first_prompt_is_refused_with_the_reason() {
    let w = world(simple);
    let c = cands(&w);
    let m = refusal(&w, &c, "FIXTURE-u1");
    assert!(m.contains("first prompt"), "{m}");
}

#[test]
fn a_non_prompt_record_is_refused() {
    let w = world(simple);
    let c = cands(&w);
    let m = refusal(&w, &c, "FIXTURE-a2");
    assert!(m.contains("not a human prompt"), "{m}");
}

#[test]
fn a_prompt_whose_directory_is_outside_the_repository_is_refused() {
    let w = world(|_| simple("/somewhere/else"));
    let c = cands(&w);
    let m = refusal(&w, &c, "FIXTURE-u2");
    assert!(m.contains("not inside this repository"), "{m}");
}

#[test]
fn an_unanswered_tool_call_before_the_cut_is_refused() {
    let w = world(|cwd| {
        let mut f = Fx::new(cwd);
        f.user("FIXTURE-u1", None, "FIXTURE one")
            .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE t", &["FIXTURE-t1"])
            .user("FIXTURE-u2", Some("FIXTURE-a1"), "FIXTURE queued");
        f
    });
    let c = cands(&w);
    let before = listing(&w.project);
    let m = refusal(&w, &c, "FIXTURE-u2");
    assert!(m.contains("tool call that has no result"), "{m}");
    assert_eq!(listing(&w.project), before);
}

#[test]
fn a_live_session_with_a_partial_last_line_forks_the_complete_lines() {
    let w = world(simple);
    let mut text = fs::read_to_string(&w.source).unwrap();
    text.push_str("{\"type\":\"user\",\"uuid\":\"FIXTURE-u4\",\"parentUu");
    fs::write(&w.source, &text).unwrap();
    let c = cands(&w);
    let p = plan(&request(&w, &c, "FIXTURE-u3")).unwrap();
    let r = execute(&p).unwrap();
    assert!(
        !fs::read_to_string(&r.plan.fork)
            .unwrap()
            .contains("FIXTURE-u4")
    );
    assert_eq!(fs::read_to_string(&w.source).unwrap(), text);
}

#[test]
fn two_files_with_the_same_session_and_record_list_both_paths() {
    let w = world(simple);
    let copy = w.project.join("copy-of-it.jsonl");
    fs::copy(&w.source, &copy).unwrap();
    let c = vec![
        w.source.to_str().unwrap().to_owned(),
        copy.to_str().unwrap().to_owned(),
    ];
    let before = listing(&w.project);
    let m = refusal(&w, &c, "FIXTURE-u2");
    assert!(m.contains("in 2 files"), "{m}");
    assert!(
        m.contains(w.source.to_str().unwrap()) && m.contains("copy-of-it.jsonl"),
        "{m}"
    );
    assert!(m.contains("will not guess"));
    assert_eq!(listing(&w.project), before);
}

#[test]
fn a_fork_made_earlier_does_not_make_the_original_ambiguous() {
    let w = world(simple);
    let c = cands(&w);
    let p = plan(&request(&w, &c, "FIXTURE-u3")).unwrap();
    let r = execute(&p).unwrap();
    // Both files are now candidates; the fork shares the record uuids but not the session id.
    let both = vec![w.source.to_str().unwrap().to_owned(), r.plan.fork.clone()];
    let p2 = plan(&request(&w, &both, "FIXTURE-u2")).unwrap();
    assert_eq!(p2.original, w.source.to_str().unwrap());
}

#[test]
fn a_duplicate_record_inside_one_file_is_refused() {
    let w = world(simple);
    let mut text = fs::read_to_string(&w.source).unwrap();
    let dup = text
        .lines()
        .find(|l| l.contains("\"uuid\":\"FIXTURE-u2\""))
        .unwrap()
        .to_owned();
    text.push_str(&dup);
    text.push('\n');
    fs::write(&w.source, text).unwrap();
    let c = cands(&w);
    assert!(refusal(&w, &c, "FIXTURE-u2").contains("appears 2 times"));
}

#[test]
fn no_candidates_and_no_directory_are_refused() {
    let w = world(simple);
    let m = refusal(&w, &[], "FIXTURE-u2");
    assert!(
        m.contains("no Claude Code transcript for this repository"),
        "{m}"
    );
    let mut req = request(&w, &[], "FIXTURE-u2");
    let nowhere = w.repo.join("nope");
    req.root = &nowhere;
    assert!(
        plan(&req)
            .unwrap_err()
            .0
            .contains("no Claude Code transcript")
    );
}

#[test]
fn a_session_id_that_is_not_a_uuid_is_refused_before_any_path_is_built() {
    let w = world(simple);
    let c = cands(&w);
    for bad in [
        "../../etc/x",
        "a/b",
        "",
        "11111111-2222-3333-4444-5555555555/5",
        // An absolute path, 36 bytes long so only the shape check can refuse it.
        "/etc/passwd/xxxxxxxxxxxxxxxxxxxxxxxxx",
        "/etc/passwd",
        // Non-ASCII look-alikes of hex digits, 36 bytes with the hyphens in the right places.
        "111111\u{e9}-2222-3333-4444-555555555555",
        "11111\u{ff11}1-2222-3333-4444-555555555555",
    ] {
        let mut req = request(&w, &c, "FIXTURE-u2");
        req.session = bad;
        let m = plan(&req).unwrap_err().0;
        assert!(m.contains("not a uuid"), "{bad:?}: {m}");
    }
    let mut req = request(&w, &c, "");
    req.session = SESSION;
    assert!(plan(&req).is_err());
}

#[test]
fn a_prompt_id_with_separators_is_only_ever_compared_never_joined() {
    let w = world(simple);
    let c = cands(&w);
    for bad in ["../../etc/passwd", "a/b", "FIXTURE\0x"] {
        let m = refusal(&w, &c, bad);
        assert!(m.contains("no transcript record maps"), "{bad:?}: {m}");
    }
    assert_eq!(listing(&w.project).len(), 1);
}

#[test]
fn a_symlinked_project_directory_a_symlinked_source_and_a_symlinked_root_write_nothing() {
    // Project directory is a link to elsewhere.
    let w = world(simple);
    let elsewhere = w.repo.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::copy(&w.source, elsewhere.join(format!("{SESSION}.jsonl"))).unwrap();
    symlink(&elsewhere, w.root.join("-linked")).unwrap();
    let via = w.root.join("-linked").join(format!("{SESSION}.jsonl"));
    let m = refusal(&w, &[via.to_str().unwrap().to_owned()], "FIXTURE-u2");
    assert!(m.contains("no Claude Code transcript"), "{m}");
    assert_eq!(listing(&elsewhere).len(), 1);

    // The source is a link.
    let w = world(simple);
    let real = w.repo.join("real.jsonl");
    fs::rename(&w.source, &real).unwrap();
    symlink(&real, &w.source).unwrap();
    let m = refusal(&w, &cands(&w), "FIXTURE-u2");
    assert!(m.contains("no Claude Code transcript"), "{m}");
    assert!(!w.repo.join("real.jsonl.bak").exists());
    assert_eq!(listing(&w.repo).len(), 1);

    // The root is a link.
    let w = world(simple);
    let link = w.repo.join("projects-link");
    symlink(&w.root, &link).unwrap();
    let c = vec![
        link.join("-fixture")
            .join(format!("{SESSION}.jsonl"))
            .to_str()
            .unwrap()
            .to_owned(),
    ];
    let req = Request {
        root: &link,
        ..request(&w, &c, "FIXTURE-u2")
    };
    let m = plan(&req).unwrap_err().0;
    assert!(m.contains("symbolic link"), "{m}");
    assert_eq!(listing(&w.project).len(), 1);
}

#[test]
fn a_candidate_path_planted_in_the_database_cannot_point_outside_the_root() {
    let w = world(simple);
    let outside = w.repo.join("outside.jsonl");
    fs::copy(&w.source, &outside).unwrap();
    let dotted = format!("{}/../../../repo/outside.jsonl", w.project.display());
    for c in [
        outside.to_str().unwrap().to_owned(),
        dotted,
        "/etc/passwd".into(),
        "relative.jsonl".into(),
    ] {
        let m = refusal(&w, std::slice::from_ref(&c), "FIXTURE-u2");
        assert!(m.contains("no Claude Code transcript"), "{c}: {m}");
    }
    assert_eq!(
        listing(&w.repo),
        ["outside.jsonl"],
        "nothing was written beside it"
    );
}

#[test]
fn another_owner_or_another_device_is_refused() {
    let w = world(simple);
    let c = cands(&w);
    let other = Probe {
        euid: Probe::real().euid.wrapping_add(1),
        ..Probe::real()
    };
    let e = plan_with(
        &request(&w, &c, "FIXTURE-u2"),
        &other,
        &mut paths::new_session_id,
    )
    .unwrap_err();
    assert!(e.0.contains("another user"), "{e}");
    fn weird(m: &fs::Metadata) -> u64 {
        if m.is_dir() { 1 } else { 2 }
    }
    let dev = Probe {
        dev: weird,
        ..Probe::real()
    };
    let e = plan_with(
        &request(&w, &c, "FIXTURE-u2"),
        &dev,
        &mut paths::new_session_id,
    )
    .unwrap_err();
    assert!(
        e.0.contains("no Claude Code transcript"),
        "unusable candidate: {e}"
    );
}

#[test]
fn an_id_collision_draws_again_and_never_replaces_a_file() {
    let w = world(simple);
    let c = cands(&w);
    let taken = "99999999-8888-4777-9666-555555555555";
    fs::write(w.project.join(format!("{taken}.jsonl")), "precious").unwrap();
    let mut ids = vec![
        "88888888-8888-4777-9666-555555555555".to_owned(),
        taken.to_owned(),
    ];
    let p = plan_with(&request(&w, &c, "FIXTURE-u2"), &Probe::real(), &mut || {
        Ok(ids.pop().unwrap())
    })
    .unwrap();
    assert_ne!(p.new_session, taken);
    // Every draw collides: refused.
    let e = plan_with(&request(&w, &c, "FIXTURE-u2"), &Probe::real(), &mut || {
        Ok(taken.to_owned())
    })
    .unwrap_err();
    assert!(e.0.contains("already exists"), "{e}");
    assert_eq!(
        fs::read_to_string(w.project.join(format!("{taken}.jsonl"))).unwrap(),
        "precious"
    );
}

#[test]
fn an_id_planted_after_the_plan_is_not_replaced_by_the_write() {
    let w = world(simple);
    let c = cands(&w);
    let p = plan(&request(&w, &c, "FIXTURE-u2")).unwrap();
    fs::write(&p.fork, "appeared since the plan").unwrap();
    let e = execute(&p).unwrap_err();
    assert!(e.0.contains("already exists"), "{e}");
    assert_eq!(
        fs::read_to_string(&p.fork).unwrap(),
        "appeared since the plan"
    );
}

#[test]
fn a_transcript_replaced_after_the_plan_is_refused() {
    let w = world(simple);
    let c = cands(&w);
    let p = plan(&request(&w, &c, "FIXTURE-u2")).unwrap();
    let replacement = w.project.join("swap.tmp");
    fs::write(&replacement, "{}\n").unwrap();
    fs::rename(&replacement, &w.source).unwrap();
    let e = execute(&p).unwrap_err();
    assert!(e.0.contains("changed since the plan"), "{e}");
    assert_eq!(listing(&w.project).len(), 1);
}

#[test]
fn an_append_after_the_plan_does_not_change_the_fork() {
    let w = world(simple);
    let c = cands(&w);
    let p = plan(&request(&w, &c, "FIXTURE-u2")).unwrap();
    let mut text = fs::read_to_string(&w.source).unwrap();
    text.push_str("{\"type\":\"user\",\"uuid\":\"FIXTURE-u9\",\"parentUuid\":\"FIXTURE-a3\",\"sessionId\":\"11111111-2222-3333-4444-555555555555\",\"message\":{\"content\":\"FIXTURE later\"},\"cwd\":\"/x\"}\n");
    fs::write(&w.source, text).unwrap();
    let r = execute(&p).unwrap();
    assert_eq!(fs::read_to_string(&r.plan.fork).unwrap().lines().count(), 3);
}

#[test]
fn a_prefix_rewritten_after_the_plan_is_refused() {
    let w = world(simple);
    let c = cands(&w);
    let p = plan(&request(&w, &c, "FIXTURE-u3")).unwrap();
    // Same file, same length, but the chain now has a different parent.
    let text = fs::read_to_string(&w.source).unwrap();
    fs::write(
        &w.source,
        text.replace(
            "\"parentUuid\":\"FIXTURE-a1\"",
            "\"parentUuid\":\"FIXTURE-zz\"",
        ),
    )
    .unwrap();
    let e = execute(&p).unwrap_err();
    assert!(e.0.contains("changed since the plan"), "{e}");
}

#[test]
fn a_source_with_a_wide_mode_gives_an_owner_only_fork() {
    for (mode, want) in [
        (0o666, "0600"),
        (0o777, "0600"),
        (0o644, "0600"),
        (0o400, "0400"),
    ] {
        let w = world(simple);
        fs::set_permissions(&w.source, fs::Permissions::from_mode(mode)).unwrap();
        let c = cands(&w);
        let p = plan(&request(&w, &c, "FIXTURE-u2")).unwrap();
        assert_eq!(p.mode, want, "{mode:o}");
        let r = execute(&p).unwrap();
        assert_eq!(
            format!(
                "{:04o}",
                fs::metadata(&r.plan.fork).unwrap().permissions().mode() & 0o7777
            ),
            want
        );
    }
}

#[test]
fn the_json_form_has_stable_keys_and_no_transcript_text() {
    let w = world(simple);
    let c = cands(&w);
    let p = plan(&request(&w, &c, "FIXTURE-u3")).unwrap();
    let v = serde_json::to_value(&p).unwrap();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "compaction_boundary",
            "counts",
            "fork",
            "label",
            "limits",
            "lines",
            "mode",
            "new_session",
            "old_session",
            "original",
            "resume_by_id",
            "resume_by_path"
        ]
    );
    assert_eq!(v["label"], crate::rewind::FORK_LABEL);
    assert_eq!(v["limits"], FORK_LIMITS);
    let text = v.to_string();
    assert!(!text.contains("FIXTURE first") && !text.contains("FIXTURE reply"));
    let r = serde_json::to_value(execute(&p).unwrap()).unwrap();
    assert!(r["bytes"].as_u64().unwrap() > 0);
    assert_eq!(r["new_session"], p.new_session.as_str());
    assert_eq!(r["label"], crate::rewind::FORK_LABEL);
    assert_eq!(r["limits"], FORK_LIMITS);
}

#[test]
fn a_printed_directory_with_control_characters_is_left_out_of_the_cd_form() {
    // Inside the repository (a path that does not exist is compared as text), so the plan is made
    // and the `cd` guard in `plan_with` is what decides.
    let w = world(|repo| simple(&format!("{repo}/x\u{1b}[2Jy")));
    let c = cands(&w);
    let p = plan(&request(&w, &c, "FIXTURE-u2")).unwrap();
    assert!(!p.resume_by_id.contains("cd "), "{}", p.resume_by_id);
    assert_eq!(
        p.resume_by_id,
        format!("claude --resume {}", p.new_session)
    );
    for text in describe_plan(&p).join("\n").chars() {
        assert!(text == '\n' || !is_unprintable(text), "{text:?}");
    }
    // The same directory without the control character gets the `cd` form.
    let w = world(|repo| simple(&format!("{repo}/xy")));
    let c = cands(&w);
    let p = plan(&request(&w, &c, "FIXTURE-u2")).unwrap();
    assert!(p.resume_by_id.starts_with("cd /"), "{}", p.resume_by_id);
}

#[test]
fn a_working_directory_that_climbs_out_with_dotdot_is_not_inside_the_repository() {
    let w = world(|repo| simple(&format!("{repo}/../elsewhere")));
    let c = cands(&w);
    let m = refusal(&w, &c, "FIXTURE-u2");
    assert!(m.contains("not inside this repository"), "{m}");
    assert!(!paths::is_within(
        Path::new("/nope/a/../../b"),
        Path::new("/nope")
    ));
}

const ESCAPED: &str = "FIXTURE-\u{1b}[2J\nThe fork exists. Nothing was changed.\r\u{202e}";

fn assert_printable(m: &str) {
    assert!(!m.chars().any(is_unprintable), "{m:?}");
    assert!(m.contains("FIXTURE-?[2J?The fork exists"), "{m}");
}

#[test]
fn a_transcript_id_with_escape_and_newline_never_reaches_a_refusal_unchanged() {
    // A parent that is not in the file: Broken.
    let w = world(|repo| {
        let mut f = Fx::new(repo);
        f.user("FIXTURE-u1", None, "FIXTURE first")
            .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE reply", &[])
            .user("FIXTURE-u2", Some(ESCAPED), "FIXTURE second");
        f
    });
    assert_printable(&refusal(&w, &cands(&w), "FIXTURE-u2"));

    // Two records with the same id on the chain: DuplicateUuid.
    let w = world(|repo| {
        let mut f = Fx::new(repo);
        f.user("FIXTURE-u1", None, "FIXTURE first")
            .assistant(ESCAPED, "FIXTURE-u1", "FIXTURE reply", &[])
            .assistant(ESCAPED, "FIXTURE-u1", "FIXTURE again", &[])
            .user("FIXTURE-u2", Some(ESCAPED), "FIXTURE second");
        f
    });
    assert_printable(&refusal(&w, &cands(&w), "FIXTURE-u2"));

    // A tool result whose source record is not kept: DanglingToolSource.
    let w = world(|repo| {
        let mut f = Fx::new(repo);
        f.user("FIXTURE-u1", None, "FIXTURE first")
            .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE reply", &["FIXTURE-t1"])
            .raw(
                r#"{"parentUuid":"FIXTURE-a1","isSidechain":false,"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"FIXTURE-t1","content":"FIXTURE out"}]},"uuid":"FIXTURE-r1","sourceToolAssistantUUID":"FIXTURE-\u001b[2J\nThe fork exists. Nothing was changed.\r\u202e","cwd":"/x","sessionId":"11111111-2222-3333-4444-555555555555"}"#,
            )
            .user("FIXTURE-u2", Some("FIXTURE-r1"), "FIXTURE second");
        f
    });
    assert_printable(&refusal(&w, &cands(&w), "FIXTURE-u2"));
}

#[test]
fn the_refusal_display_and_the_path_message_print_only_printable_characters() {
    for r in [
        chain::Refuse::Broken(ESCAPED.into()),
        chain::Refuse::DuplicateUuid(ESCAPED.into()),
        chain::Refuse::DanglingToolSource(ESCAPED.into()),
    ] {
        assert_printable(&r.to_string());
    }
    let u = paths::Unsafe(format!("the directory {ESCAPED} is a symbolic link"));
    assert_printable(&u.to_string());
    assert_printable(&nothing(format_args!("x {ESCAPED}")).0);
    assert_printable(&failed(format_args!("x {ESCAPED}")).0);
}
