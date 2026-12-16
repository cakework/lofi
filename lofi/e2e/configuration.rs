use crate::support::{
    stop_text_response, stream_events, text_response, tool_calls_response, tool_response, Fixture,
    MockResponse, MockServer, WAIT,
};

#[test]
fn automatic_policy_approval_uses_the_configured_model_and_skips_the_modal() {
    let server = MockServer::start(vec![
        tool_response(
            "auto-policy-call",
            r#"return await lofi.bash({ cmd: "printf auto-policy-file > auto-approved.txt" });"#,
        ),
        text_response(r#"{"risk":"low","reason":"fixture approval"}"#),
        text_response("auto policy final answer"),
    ]);
    let fixture = Fixture::new(&server);
    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        r#"[auto_mode]
enable = true
model = "mock/alt"
max_tokens = 128
"#,
    )
    .unwrap();
    let mut tui = fixture.spawn(&[]);

    tui.submit("use automatic policy approval");
    tui.wait_for("auto policy final answer", WAIT);

    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("auto-approved.txt")).unwrap(),
        "auto-policy-file"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].body.contains("shell-command risk evaluator"));
    assert!(requests[1].body.contains("auto-approved.txt"));
    assert!(requests[1].body.contains(r#""model":"alt""#));
    assert!(requests[1].body.contains(r#""max_completion_tokens":128"#));
}

#[test]
fn an_explicit_ask_rule_keeps_automatic_approval_out() {
    let server = MockServer::start(vec![
        tool_response(
            "explicit-ask-call",
            r#"return await lofi.bash({ cmd: "printf explicit-rule-file > explicit-rule.txt" });"#,
        ),
        text_response("explicit rule final answer"),
    ]);
    let fixture = Fixture::new(&server);
    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        r#"[[ask]]
match = "printf explicit-rule-file"
mode = "prefix"

[auto_mode]
enable = true
model = "mock/alt"
max_tokens = 128
"#,
    )
    .unwrap();
    let mut tui = fixture.spawn(&[]);

    tui.submit("use the explicit rule");
    tui.wait_for("Permission Required", WAIT);
    assert!(
        !fixture.workspace.join("explicit-rule.txt").exists(),
        "the evaluator must not run the command"
    );
    tui.send(b"a");
    tui.wait_for("explicit rule final answer", WAIT);

    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("explicit-rule.txt")).unwrap(),
        "explicit-rule-file"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "the evaluator must never be asked");
    assert!(
        !requests[1].body.contains("risk evaluator"),
        "{}",
        requests[1].body
    );
}

#[test]
fn automatic_policy_approval_accepts_a_provider_and_model_pair() {
    let server = MockServer::start(vec![
        tool_response(
            "auto-policy-split-call",
            r#"return await lofi.bash({ cmd: "printf split-policy-file > split-approved.txt" });"#,
        ),
        text_response(r#"{"risk":"low","reason":"fixture approval"}"#),
        text_response("split policy final answer"),
    ]);
    let fixture = Fixture::new(&server);
    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        r#"[auto_mode]
enable = true
provider = "mock"
model = "alt"
max_tokens = 128
"#,
    )
    .unwrap();
    let mut tui = fixture.spawn(&[]);

    tui.submit("use automatic policy approval");
    tui.wait_for("split policy final answer", WAIT);

    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("split-approved.txt")).unwrap(),
        "split-policy-file"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].body.contains("shell-command risk evaluator"));
    assert!(requests[1].body.contains(r#""model":"alt""#));
}

#[test]
fn bash_env_file_values_are_available_to_commands_and_redacted_from_context() {
    let server = MockServer::start(vec![
        tool_response(
            "bash-env-call",
            r#"return await lofi.bash({ cmd: "printf $FIXTURE_SECRET" });"#,
        ),
        text_response("bash environment final answer"),
    ]);
    let fixture = Fixture::new(&server);
    let env_file = fixture.config.parent().unwrap().join("fixture.env");
    std::fs::write(&env_file, "FIXTURE_SECRET=fixture-secret-value\n").unwrap();
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        format!(
            "[bash]\nstrip_env = true\nenv_file = {:?}\n\n{config}",
            env_file.display().to_string()
        ),
    )
    .unwrap();
    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        "yolo = true\n",
    )
    .unwrap();
    let mut tui = fixture.spawn(&[]);

    tui.submit("exercise configured bash environment");
    tui.wait_for("bash environment final answer", WAIT);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].body.contains("[redacted]"));
    assert!(!requests[1].body.contains("fixture-secret-value"));
    assert!(!fixture
        .events()
        .iter()
        .any(|event| event.to_string().contains("fixture-secret-value")));
}

#[test]
fn remote_model_discovery_maps_fields_and_uses_the_cache_when_offline() {
    let models = serde_json::json!({
        "data": [{
            "id": "remote-thinking-model",
            "name": "Remote Thinking Model",
            "context_length": 64000,
            "preferred_api": "responses"
        }]
    });
    let server = MockServer::start(vec![MockResponse::json(&models)]);
    let fixture = Fixture::new(&server);
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        format!(
            r#"{config}
[providers.discovery]
base_url = "{}"
api_type = "openai-completions"
no_auth = true

[providers.discovery.auto_models]
enabled = true
models_url = "{}/models"
auth = false
ttl_seconds = 3600
api_type_field = "preferred_api"
thinking_level = "high"
thinking_levels = ["low", "high"]

[providers.discovery.auto_models.api_type_mappings]
responses = "openai-responses"

[providers.discovery.auto_models.field_mappings]
name = "name"
context_window = "context_length"
"#,
            server.url(),
            server.url()
        ),
    )
    .unwrap();

    let online = fixture.output(&["models"]);
    assert!(
        online.status.success(),
        "{}",
        String::from_utf8_lossy(&online.stderr)
    );
    let stdout = String::from_utf8_lossy(&online.stdout);
    assert!(stdout.contains("discovery/remote-thinking-model — Remote Thinking Model"));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/models");
    assert!(!requests[0]
        .headers
        .to_ascii_lowercase()
        .contains("authorization:"));
    drop(server);

    let cached = fixture.output(&["models"]);
    assert!(
        cached.status.success(),
        "{}",
        String::from_utf8_lossy(&cached.stderr)
    );
    assert!(String::from_utf8_lossy(&cached.stdout)
        .contains("discovery/remote-thinking-model — Remote Thinking Model"));
}

#[test]
fn discovered_model_inherits_intent_recovery_from_provider_config() {
    let models = serde_json::json!({ "data": [{ "id": "broken-template" }] });
    let server = MockServer::start(vec![
        MockResponse::json(&models),
        stop_text_response("I will run the tests next."),
        text_response("auto model continuation answer"),
    ]);
    let fixture = Fixture::new(&server);
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        format!(
            r#"{config}
[providers.auto-recovery]
base_url = "{}"
api_type = "openai-completions"
no_auth = true

[providers.auto-recovery.auto_models]
enabled = true
models_url = "{}/models"
auth = false
ttl_seconds = 3600

[providers.auto-recovery.auto_continue]
intent = true
"#,
            server.url(),
            server.url()
        ),
    )
    .unwrap();

    let output = fixture.output(&[
        "--model",
        "auto-recovery/broken-template",
        "--print",
        "exercise discovered model recovery",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("auto model continuation answer"));
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].path, "/models");
    assert!(requests[2].body.contains("Continue the task now"));
}

#[test]
fn automatic_policy_approval_uses_a_discovered_model() {
    let models = serde_json::json!({
        "data": [{ "id": "remote-evaluator", "context_length": 64000 }]
    });
    let server = MockServer::start(vec![
        MockResponse::json(&models),
        tool_response(
            "auto-policy-discovered-call",
            r#"return await lofi.bash({ cmd: "printf discovered-policy-file > discovered-approved.txt" });"#,
        ),
        text_response(r#"{"risk":"low","reason":"fixture approval"}"#),
        text_response("discovered policy final answer"),
    ]);
    let fixture = Fixture::new(&server);
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        format!(
            r#"{config}
[providers.sample]
base_url = "{}"
api_type = "openai-completions"
no_auth = true

[providers.sample.auto_models]
enabled = true
models_url = "{}/models"
auth = false
ttl_seconds = 3600
"#,
            server.url(),
            server.url()
        ),
    )
    .unwrap();
    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        r#"[auto_mode]
enable = true
max_tokens = 4096
model = "remote-evaluator"
provider = "sample"
"#,
    )
    .unwrap();
    let mut tui = fixture.spawn(&["--model", "mock/chat"]);

    tui.submit("use automatic policy approval");
    tui.wait_for("discovered policy final answer", WAIT);

    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("discovered-approved.txt")).unwrap(),
        "discovered-policy-file"
    );
    let requests = server.requests();
    assert_eq!(requests[0].path, "/models");
    let evaluator = requests
        .iter()
        .find(|request| request.body.contains("shell-command risk evaluator"))
        .expect("the evaluator ran");
    assert!(evaluator.body.contains(r#""model":"remote-evaluator""#));
}

#[test]
fn policy_explain_covers_custom_rules_wrappers_redirects_and_heredocs() {
    let server = MockServer::start(Vec::new());
    let fixture = Fixture::new(&server);
    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        r#"[[allow]]
match = "fixture-tool"
mode = "prefix"

[[ask]]
match = "fixture-ask --confirm"
mode = "substring"

[[deny]]
match = "fixture-deny: --never"
mode = "args"

[[wrappers]]
name = "fixture-wrap"
kind = "shell_c"

[redirects]
action = "deny"
safe_targets = ["/dev/null"]

[heredocs]
action = "deny"
"#,
    )
    .unwrap();

    for (command, bash, job) in [
        (
            "fixture-tool read value",
            "lofi.bash: ✓ allow",
            "lofi.jobSpawn: ✓ allow",
        ),
        (
            "printf before; fixture-ask --confirm now",
            "lofi.bash: ? ask",
            "lofi.jobSpawn: ? ask",
        ),
        (
            "fixture-deny one --never",
            "lofi.bash: ✗ deny",
            "lofi.jobSpawn: ✗ deny",
        ),
        (
            "fixture-wrap -c 'fixture-tool wrapped'",
            "lofi.bash: ✓ allow",
            "lofi.jobSpawn: ✓ allow",
        ),
        (
            "fixture-tool write > /dev/null",
            "lofi.bash: ✓ allow",
            "lofi.jobSpawn: ✓ allow",
        ),
        (
            "fixture-tool write > output.txt",
            "lofi.bash: ✗ deny",
            "lofi.jobSpawn: ✗ deny",
        ),
        (
            "fixture-tool read <<EOF",
            "lofi.bash: ✗ deny",
            "lofi.jobSpawn: ✗ deny",
        ),
        (
            "fixture-tool read &",
            "lofi.bash: ✗ deny",
            "lofi.jobSpawn: ✗ deny",
        ),
    ] {
        let output = fixture.output(&["policy", "explain", command]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for headline in [bash, job] {
            assert!(
                stdout.contains(&format!("{headline}\n")),
                "command={command} stdout={stdout}"
            );
        }
    }
    assert_eq!(server.request_count(), 0);

    // A configured rule names itself, so the user can read why the decision
    // was reserved.
    let output = fixture.output(&[
        "policy",
        "explain",
        "printf before; fixture-ask --confirm now",
    ]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("▌ ask rule `fixture-ask --confirm` (substring)\n"),
        "stdout={stdout}"
    );

    assert!(stdout.contains("Tokens:\n"), "stdout={stdout}");
}

#[test]
fn a_deny_rule_and_yolo_have_process_level_wire_behavior() {
    let server = MockServer::start(vec![
        tool_response(
            "denied-call",
            r#"return await lofi.bash({ cmd: "cargo build" });"#,
        ),
        text_response("denied policy answer"),
        tool_response(
            "yolo-call",
            r#"return await lofi.bash({ cmd: "printf yolo-ran > yolo.txt" });"#,
        ),
        text_response("yolo policy answer"),
    ]);
    let fixture = Fixture::new(&server);

    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        "[[deny]]\nmatch = \"cargo\"\nmode = \"prefix\"\n",
    )
    .unwrap();
    let mut denied = fixture.spawn(&[]);
    denied.submit("run a denied policy command");
    denied.wait_for("denied policy answer", WAIT);
    assert!(!fixture.workspace.join("target").exists());
    let requests = server.requests();
    // The status word, not the prompt's own "denied": this must fail if the
    // command ran.
    assert!(requests[1].body.contains(r#"\"status\":\"blocked\""#));

    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        "yolo = true\n",
    )
    .unwrap();
    let mut yolo = fixture.spawn(&[]);
    yolo.submit("run a yolo policy command");
    yolo.wait_for("yolo policy answer", WAIT);
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("yolo.txt")).unwrap(),
        "yolo-ran"
    );
    assert_eq!(server.request_count(), 4);
}

#[test]
fn policy_explain_names_the_matched_steer_rule() {
    let server = MockServer::start(Vec::new());
    let fixture = Fixture::new(&server);
    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        "[[steer]]\nmatch = \"git\"\nmode = \"prefix\"\nhint = \"Use jj instead: jj status, jj diff -s, jj commit.\"\n",
    )
    .unwrap();

    let output = fixture.output(&["policy", "explain", "git status"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(
            "$ git status\n\nTokens:\n1. git (program)\n2. status (arg)\n\nlofi.bash: ✗ steer (overridable)\n▌ Steering: Use jj instead: jj status, jj diff -s, jj commit.\n▌ Set steer: false to run this command.\n\nlofi.jobSpawn: ✗ steer (overridable)\n▌ Steering: Use jj instead: jj status, jj diff -s, jj commit.\n▌ Set steer: false to run this command.\n"
        ),
        "stdout={stdout}"
    );
    // No rule matched, so there is no evaluation section.
    assert!(!stdout.contains("Policy evaluation:"), "stdout={stdout}");

    // The sleep rule covers bash alone: jobSpawn asks instead.
    let builtin = fixture.output(&["policy", "explain", "sleep 5"]);
    assert!(builtin.status.success());
    let stdout = String::from_utf8_lossy(&builtin.stdout);
    assert!(
        stdout.contains(
            "lofi.bash: ✗ steer (overridable)\n▌ Steering: this command is a foreground sleep."
        ),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("lofi.jobSpawn: ? ask\n▌ no rule matches `sleep 5`\n"),
        "stdout={stdout}"
    );

    // A rule names a program, not a word anywhere in the command.
    let plain = fixture.output(&["policy", "explain", "grep -rn git ."]);
    assert!(plain.status.success());
    let stdout = String::from_utf8_lossy(&plain.stdout);
    assert!(!stdout.contains("✗ steer"), "stdout={stdout}");
    assert_eq!(server.request_count(), 0);
}

#[test]
fn a_steer_entry_turns_a_builtin_rule_off() {
    let server = MockServer::start(Vec::new());
    let fixture = Fixture::new(&server);
    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        "[[steer]]\nmatch = \"sleep\"\nenabled = false\n",
    )
    .unwrap();

    let sleep = fixture.output(&["policy", "explain", "sleep 5"]);
    assert!(
        sleep.status.success(),
        "{}",
        String::from_utf8_lossy(&sleep.stderr)
    );
    let stdout = String::from_utf8_lossy(&sleep.stdout);
    assert!(!stdout.contains("foreground sleep"), "stdout={stdout}");
    assert!(stdout.contains("lofi.bash: ? ask"), "stdout={stdout}");

    let cli = fixture.output(&["policy", "explain", "claude -p hi"]);
    assert!(cli.status.success());
    let stdout = String::from_utf8_lossy(&cli.stdout);
    assert!(stdout.contains("claude CLI"), "stdout={stdout}");
    assert!(
        stdout.contains("lofi.bash: ✗ steer (overridable)"),
        "stdout={stdout}"
    );
    assert_eq!(server.request_count(), 0);
}

#[test]
fn a_steer_rule_refuses_a_session_run_and_steer_false_opts_out() {
    let server = MockServer::start(vec![
        tool_response(
            "steer-call",
            r#"return await lofi.bash({ cmd: "printf steered > steered.txt" });"#,
        ),
        text_response("steered answer"),
        tool_response(
            "steer-opt-out-call",
            r#"return await lofi.bash({ cmd: "printf opted-out > opt-out.txt", steer: false });"#,
        ),
        text_response("opt-out answer"),
    ]);
    let fixture = Fixture::new(&server);
    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        "yolo = true

[[steer]]
match = \"printf\"\nmode = \"prefix\"\nhint = \"Use lofi.read instead.\"\n",
    )
    .unwrap();

    let mut steered = fixture.spawn(&[]);
    steered.submit("run a steered command");
    steered.wait_for("steered answer", WAIT);
    assert!(!fixture.workspace.join("steered.txt").exists());
    let requests = server.requests();
    assert!(
        requests[1]
            .body
            .contains("Steering: Use lofi.read instead."),
        "{}",
        requests[1].body
    );
    // The tool result travels inside the next request, quotes escaped.
    assert!(requests[1].body.contains(r#"\"status\":\"blocked\""#));

    let mut opted_out = fixture.spawn(&[]);
    opted_out.submit("run an opted-out command");
    opted_out.wait_for("opt-out answer", WAIT);
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("opt-out.txt")).unwrap(),
        "opted-out"
    );
}

#[test]
fn a_deny_approval_refuses_an_allowed_command_and_the_record_counts_it() {
    let server = MockServer::start(vec![
        tool_response(
            "denied-approval-call",
            r#"return await lofi.bash({ cmd: "printf ran > denied-run.txt" });"#,
        ),
        text_response("deny approval answer"),
    ]);
    // The policy allows everything here, so a command that runs leaves a
    // file behind: the test fails unless the mode itself blocks the call.
    let fixture = Fixture::new(&server);
    let path = fixture.workspace.join("deny-approval.json");
    let output = fixture.output(&[
        "--print",
        "run a denied command",
        "--approval",
        "deny",
        "--summary",
        path.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("1 command was refused by the shell policy"),
        "stderr={stderr}"
    );
    assert!(!fixture.workspace.join("denied-run.txt").exists());
    // The reason names the mode, so the call was refused by deny-all rather
    // than by a policy rule.
    let requests = server.requests();
    assert!(
        requests[1].body.contains("deny all commands"),
        "{}",
        requests[1].body
    );
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(record["refused_commands"], 1, "{record}");
}

#[test]
fn a_refused_command_streams_as_refused_and_a_failed_call_as_error() {
    let server = MockServer::start(vec![
        tool_response(
            "refused-stream-call",
            r#"return await lofi.bash({ cmd: "printf ran > refused-stream.txt" });"#,
        ),
        tool_response("failed-stream-call", r#"throw new Error("failed call");"#),
        text_response("refused stream answer"),
    ]);
    let fixture = Fixture::new(&server);
    let output = fixture.output(&[
        "--print",
        "run a refused command",
        "--approval",
        "deny",
        "--output-format",
        "jsonl",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.workspace.join("refused-stream.txt").exists());
    // The human warning stays on stderr, out of the stream.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("1 command was refused by the shell policy"),
        "stderr={stderr}"
    );

    let events = stream_events(&output.stdout);
    let ends: Vec<&serde_json::Value> = events
        .iter()
        .filter(|event| event["type"] == "tool_end")
        .collect();
    assert_eq!(ends.len(), 2, "{events:?}");
    // The script returned the blocked value, so only the refusal count tells
    // this call apart from one that ran.
    assert_eq!(ends[0]["status"], "refused", "{}", ends[0]);
    assert_eq!(ends[1]["status"], "error", "{}", ends[1]);
}

#[test]
fn a_refusal_marks_only_the_call_that_ran_the_command() {
    let server = MockServer::start(vec![
        tool_calls_response(&[
            ("clean-round-call", "return 1;"),
            (
                "refused-round-call",
                r#"return await lofi.bash({ cmd: "printf ran > refused-round.txt" });"#,
            ),
        ]),
        text_response("round refusal answer"),
    ]);
    let fixture = Fixture::new(&server);
    let output = fixture.output(&[
        "--print",
        "run two calls in one round",
        "--approval",
        "deny",
        "--output-format",
        "jsonl",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.workspace.join("refused-round.txt").exists());

    let events = stream_events(&output.stdout);
    let ends: Vec<(&str, &str)> = events
        .iter()
        .filter(|event| event["type"] == "tool_end")
        .map(|event| {
            (
                event["id"].as_str().unwrap(),
                event["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        ends,
        vec![
            ("clean-round-call", "ok"),
            ("refused-round-call", "refused")
        ],
        "{events:?}"
    );
}

#[test]
fn an_allow_all_approval_runs_a_command_the_policy_would_prompt_for() {
    let server = MockServer::start(vec![
        tool_response(
            "allowed-approval-call",
            r#"return await lofi.bash({ cmd: "printf ran > allowed-run.txt" });"#,
        ),
        text_response("allow approval answer"),
    ]);
    let fixture = Fixture::asking(&server);
    let path = fixture.workspace.join("allow-approval.json");
    let output = fixture.output(&[
        "--print",
        "run an approved command",
        "--approval",
        "allow-all",
        "--summary",
        path.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("allowed-run.txt")).unwrap(),
        "ran"
    );
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(record["refused_commands"], 0, "{record}");
}

#[test]
fn the_bash_approval_key_sets_the_mode_a_run_starts_in() {
    let server = MockServer::start(vec![
        tool_response(
            "configured-approval-call",
            r#"return await lofi.bash({ cmd: "printf ran > configured-run.txt" });"#,
        ),
        text_response("configured approval answer"),
    ]);
    let fixture = Fixture::new(&server);
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        format!("{config}\n[bash]\napproval = \"deny\"\n"),
    )
    .unwrap();
    let path = fixture.workspace.join("configured-approval.json");
    let output = fixture.output(&[
        "--print",
        "run a configured command",
        "--summary",
        path.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.workspace.join("configured-run.txt").exists());
    let requests = server.requests();
    assert!(
        requests[1].body.contains("deny all commands"),
        "{}",
        requests[1].body
    );
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(record["refused_commands"], 1, "{record}");
}

#[test]
fn the_approval_flag_overrides_the_configured_mode() {
    let server = MockServer::start(vec![
        tool_response(
            "override-approval-call",
            r#"return await lofi.bash({ cmd: "printf ran > override-run.txt" });"#,
        ),
        text_response("override approval answer"),
    ]);
    let fixture = Fixture::new(&server);
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        format!("{config}\n[bash]\napproval = \"deny\"\n"),
    )
    .unwrap();
    let path = fixture.workspace.join("override-approval.json");
    let output = fixture.output(&[
        "--print",
        "run an overridden command",
        "--approval",
        "allow-all",
        "--summary",
        path.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("override-run.txt")).unwrap(),
        "ran"
    );
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(record["refused_commands"], 0, "{record}");
}

#[test]
fn a_failed_run_still_reports_the_commands_the_policy_refused() {
    // The tool round is refused and the next request fails, so the record is
    // the only place the caller can learn that the run lost a command.
    let server = MockServer::start(vec![
        tool_response(
            "failed-run-approval-call",
            r#"return await lofi.bash({ cmd: "printf ran > failed-run.txt" });"#,
        ),
        MockResponse::error(400, "bad request marker"),
    ]);
    let fixture = Fixture::new(&server);
    let path = fixture.workspace.join("failed-approval.json");
    let output = fixture.output(&[
        "--print",
        "run a refused command",
        "--approval",
        "deny",
        "--summary",
        path.to_str().unwrap(),
    ]);
    assert!(!output.status.success(), "the provider error fails the run");
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(record["status"], "failed", "{record}");
    assert_eq!(record["refused_commands"], 1, "{record}");
}

#[test]
fn a_removed_policy_mode_fails_to_load() {
    let server = MockServer::start(Vec::new());
    let fixture = Fixture::new(&server);
    std::fs::write(
        fixture.config.parent().unwrap().join("policy.toml"),
        "mode = \"workspace_write\"\n",
    )
    .unwrap();
    let output = fixture.output(&["policy", "explain", "ls"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("mode` was removed"), "stderr={stderr}");
    assert_eq!(server.request_count(), 0);
}

#[test]
fn filesystem_secret_boundaries_hold_across_symlinks_and_chunked_output() {
    let server = MockServer::start(vec![
        tool_response(
            "boundary-call",
            r#"const results = {};
for (const [name, run] of Object.entries({
  outside: () => lofi.read("../config.toml"),
  linked: () => lofi.read("linked-secret.txt"),
  huge: () => lofi.bash({
    cmd: "printenv FIXTURE_SECRET; i=0; while [ $i -lt 1200 ]; do echo chunk-$i; i=$((i+1)); done; printenv FIXTURE_SECRET",
  }),
})) {
  results[name] = await run().then(
    (value) => ({ ok: true, value }),
    (error) => ({ ok: false, error: String(error) }),
  );
}
return results;"#,
        ),
        text_response("boundary final answer"),
    ]);
    let fixture = Fixture::new(&server);
    let env_file = fixture.config.parent().unwrap().join("boundary.env");
    std::fs::write(&env_file, "FIXTURE_SECRET=fixture-secret-value\n").unwrap();
    std::os::unix::fs::symlink(&env_file, fixture.workspace.join("linked-secret.txt")).unwrap();
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        format!(
            "[bash]\nstrip_env = true\nenv_file = {:?}\n\n{config}",
            env_file.display().to_string()
        ),
    )
    .unwrap();
    fixture.set_truncation(1, 64);

    let mut tui = fixture.spawn(&[]);
    tui.submit("exercise filesystem secret boundaries");
    tui.wait_for("boundary final answer", WAIT);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let body = &requests[1].body;
    assert!(
        body.matches("path escapes workspace").count() >= 2,
        "{body}"
    );
    assert!(body.contains("[redacted]"), "{body}");
    assert!(!requests[1].body.contains("fixture-secret-value"));
    assert!(!fixture
        .events()
        .iter()
        .any(|event| event.to_string().contains("fixture-secret-value")));
}
