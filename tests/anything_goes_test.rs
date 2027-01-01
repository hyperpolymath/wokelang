// SPDX-License-Identifier: MPL-2.0
// Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
//! `woke run --anything-goes`, through the command line, as a person meets it.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Ran {
    out: Vec<String>,
    report: String,
}

fn woke(name: &str, source: &str, flags: &[&str]) -> Ran {
    let dir = std::env::temp_dir().join(format!("woke-goes-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("program.woke");
    std::fs::write(&file, source).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_woke"))
        .arg("run")
        .args(flags)
        .arg(&file)
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(20) {
            child.kill().unwrap();
            panic!("{name} did not end");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success(), "{name} crashed: {result:?}");
    Ran {
        out: String::from_utf8(result.stdout)
            .unwrap()
            .lines()
            .map(String::from)
            .collect(),
        report: String::from_utf8(result.stderr).unwrap(),
    }
}

fn goes(name: &str, body: &str) -> Ran {
    woke(name, body, &["--anything-goes"])
}

#[test]
fn an_ordinary_run_still_stops() {
    let source = "to main() {\n    print(\"one\");\n    print(1 / 0);\n    print(\"two\");\n}\n";
    let ran = woke("ordinary", source, &[]);
    assert_eq!(ran.out, ["one"]);
    let ran = goes("carries-on", source);
    assert_eq!(ran.out, ["one", "[missing, see 1]", "two"]);
    assert!(ran.report.contains("1. Line 3: Division by zero"));
}

#[test]
fn a_sound_program_is_unchanged() {
    let source = "to main() {\n    remember t = 0;\n    repeat 4 times { t = t + 2; }\n    when t == 8 { print(\"eight\"); } otherwise { print(\"no\"); }\n    print(t);\n}\n";
    let ran = goes("sound", source);
    assert_eq!(ran.out, woke("sound-ordinary", source, &[]).out);
    assert!(ran.report.contains("nothing was missing"));
}

#[test]
fn missing_is_catching_and_says_where_it_went() {
    let ran = goes(
        "catching",
        "to main() {\n    remember a = 10 / 0;\n    remember b = a + 1;\n    remember c = 5;\n    print(b);\n    print(c);\n    print(b == b);\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]", "5", "[missing, see 1]"]);
    assert!(ran.report.contains("It affected lines 2, 3, 5, 7."));
}

#[test]
fn two_problems_are_both_named() {
    let ran = goes(
        "two",
        "to main() {\n    remember a = 1 / 0;\n    remember b = nowhere;\n    print(a + b);\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1 and 2]"]);
}

#[test]
fn a_choice_is_not_guessed_and_leaves_no_stale_value() {
    let ran = goes(
        "choice",
        "to main() {\n    remember price = 10;\n    remember member = 1 / 0 == 1;\n    when member { price = 5; print(\"yes\"); } otherwise { price = 20; print(\"no\"); }\n    print(price);\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]"]);
}

#[test]
fn a_skipped_call_that_sets_a_name_makes_it_missing() {
    let ran = goes(
        "call",
        "to change() { total = 99; }\nto main() {\n    remember total = 1;\n    when nowhere { change(); }\n    print(total);\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]"]);
}

#[test]
fn a_skipped_give_back_makes_the_answer_missing() {
    let ran = goes(
        "give-back",
        "to pick() {\n    when nowhere { give back 1; }\n    give back 2;\n}\nto main() { print(pick()); }\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]"]);
}

#[test]
fn loops_end_and_what_they_set_is_missing() {
    let ran = goes(
        "loops",
        "to main() {\n    remember i = 0;\n    remember n = 0;\n    while i < 3 { i = i + nowhere; n = n + 1; }\n    print(n);\n    remember m = 7;\n    repeat nowhere times { m = 8; }\n    print(m);\n    print(\"end\");\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]", "[missing, see 2]", "end"]);
}

#[test]
fn a_loop_whose_counter_is_misspelt_still_ends() {
    let ran = goes(
        "endless",
        "to main() {\n    remember m = 0;\n    while m < 3 { mm = m + 1; }\n    print(\"end\");\n}\n",
    );
    assert_eq!(ran.out, ["end"]);
}

#[test]
fn a_misspelt_way_out_of_a_loop_still_ends() {
    let ran = goes(
        "way-out",
        "to main() {\n    remember m = 0;\n    while true { m = m + 1; when m == 3 { brek; } }\n    print(m);\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]"]);
}

#[test]
fn workers_carry_on_and_are_granted_nothing() {
    let ran = goes(
        "worker",
        "#care or;\nworker w {\n    only if okay \"file.write\" { print(\"inside\"); }\n    remember a = 1 / 0;\n    print(\"worked\");\n}\nto main() { spawn worker w; }\n",
    );
    assert_eq!(ran.out, ["worked"]);
    assert!(ran.report.contains("Line 4: Division by zero"));
}

#[test]
fn a_statement_that_cannot_be_read_is_left_out() {
    let ran = goes(
        "unreadable",
        "to main() {\n    remember a = 1;\n    a = 2 + ;\n    print(a);\n    remember b = * 3;\n    print(b);\n    print(\"still here\");\n}\n",
    );
    assert_eq!(
        ran.out,
        ["[missing, see 1]", "[missing, see 2]", "still here"]
    );
}

#[test]
fn a_forgotten_semicolon_costs_one_statement() {
    let ran = goes(
        "semicolon",
        "to main() {\n    remember a = 1\n    remember b = 2;\n    print(a);\n    print(b);\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]", "2"]);
}

#[test]
fn a_broken_function_does_not_take_the_others_with_it() {
    let ran = goes(
        "function",
        "to broken(( {\n    give back 1;\n}\n\nto main() {\n    print(\"hello\");\n    print(broken());\n}\n",
    );
    assert_eq!(ran.out, ["hello", "[missing, see 2]"]);
}

#[test]
fn consent_is_not_relaxed() {
    // `#care or;` grants everything in an ordinary run. Not here.
    let source = "#care or;\nto main() {\n    only if okay \"file.write\" { print(\"inside\"); }\n    print(\"after\");\n}\n";
    assert_eq!(
        woke(
            "consent-ordinary",
            "#care or;\nto main() { only if okay \"file.write\" { print(\"inside\"); } }\n",
            &[]
        )
        .out,
        ["inside"]
    );
    let ran = goes("consent", source);
    assert_eq!(ran.out, ["after"]);
    assert!(ran.report.contains("file.write"));
}

#[test]
fn complain_still_stops() {
    let ran = goes(
        "complain",
        "to guard() { complain \"not today\"; }\nto main() {\n    print(1 / 0);\n    guard();\n    print(\"past the guard\");\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]"]);
    assert!(ran.report.contains("I stopped early: not today"));
}

#[test]
fn attempt_safely_still_handles_its_own_problems() {
    let source = "to risky() { give back 1 / 0; }\nto main() {\n    remember x = 1;\n    attempt safely { x = 2; risky(); x = 3; } or reassure \"never mind\";\n    print(x);\n}\n";
    let ran = goes("attempt", source);
    assert_eq!(ran.out, ["2"]);
    assert_eq!(ran.out, woke("attempt-ordinary", source, &[]).out);
    assert!(ran.report.contains("nothing was missing"));
}

#[test]
fn nothing_crashes_it() {
    let ran = goes(
        "deep",
        "to down(n) { give back down(n + 1); }\nto main() {\n    print(9223372036854775807 + 1);\n    print(down(0));\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]"]);
    assert!(ran.report.contains("called itself"));

    for (i, source) in [
        "",
        "}",
        "to",
        "to main() {",
        "to main() { when",
        "((((",
        "é ☃ $",
        "to main() { a = ; } }",
        "to main() { @ }",
        "to main() { decide based on",
    ]
    .iter()
    .enumerate()
    {
        assert!(!goes(&format!("scrap{i}"), source).report.is_empty());
    }
}

/// Every file cut short at every point must end, and must not crash. This is
/// how a program looks while somebody is still typing it.
#[test]
fn a_half_typed_program_always_ends() {
    let source = "to add(a, b) {\n    give back a + b;\n}\n\nto main() {\n    remember xs = [1, 2, 3];\n    repeat 2 times { print(add(xs[0], 4)); }\n    when xs[1] > 1 { print(\"big\"); } otherwise { print(\"small\"); }\n    attempt safely { print(xs[9]); } or reassure \"fine\";\n}\n";
    let started = Instant::now();
    for cut in (0..=source.len()).filter(|c| source.is_char_boundary(*c)) {
        let (program, problems) = wokelang::anything_goes::read(&source[..cut]);
        if cut == source.len() {
            assert!(problems.list.is_empty());
            assert_eq!(program.items.len(), 2);
        }
    }
    // Leaving out each character in turn reaches the other mistakes.
    for (at, c) in source.char_indices() {
        let mut changed = source.to_string();
        changed.replace_range(at..at + c.len_utf8(), "");
        wokelang::anything_goes::read(&changed);
    }
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[test]
fn an_unreadable_character_is_not_read_around() {
    let ran = goes(
        "stray",
        "to main() {\n    remember x = 1 $ + 2;\n    print(x);\n    remember y = 1;\n    when y $ > 0 {\n        y = 5;\n    }\n    print(y);\n    $\n    print(\"fine\");\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]", "[missing, see 2]", "fine"]);
    assert!(ran.report.contains("I could not read `$`"));
}

#[test]
fn both_branches_count_when_neither_is_chosen() {
    let ran = goes(
        "both-branches",
        "to choose() {\n    when 1 / 0 > 0 { give back 1; } otherwise { total = 2; }\n}\nto main() {\n    remember total = 1;\n    choose();\n    print(total);\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]"]);
}

#[test]
fn a_skipped_call_does_not_touch_names_of_its_own() {
    let ran = goes(
        "own-names",
        "to change(x) {\n    x = 2;\n    remember y = 3;\n    y = 4;\n    z = 5;\n}\nto main() {\n    remember x = 1;\n    remember y = 1;\n    remember z = 1;\n    when 1 / 0 > 0 { change(0); }\n    print(x);\n    print(y);\n    print(z);\n}\n",
    );
    assert_eq!(ran.out, ["1", "1", "[missing, see 1]"]);
}

#[test]
fn an_earlier_problem_is_kept_when_a_change_might_not_have_happened() {
    let ran = goes(
        "kept",
        "to main() {\n    remember x = 1 / 0;\n    when 2 / 0 > 0 { x = 2; }\n    print(x);\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1 and 2]"]);
}

#[test]
fn a_number_means_the_same_problem_in_a_worker() {
    let ran = goes(
        "worker-numbers",
        "worker w {\n    remember a = * 3;\n    remember b = 1 / 0;\n    print(a);\n    print(b);\n}\nto main() { spawn worker w; }\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]", "[missing, see 2]"]);
    assert!(ran.report.contains("2. Line 3: Division by zero"));
}

#[test]
fn a_missing_message_arrives_and_an_unsent_one_is_not_waited_for() {
    let ran = goes(
        "channel",
        "to main() {\n    remember ch = makeChan();\n    chanSend(ch, 1 / 0);\n    print(chanRecv(ch));\n    print(chanRecv(ch));\n    print(\"done\");\n}\n",
    );
    assert_eq!(ran.out.len(), 3, "{:?}", ran.out);
    assert!(ran.out[0].contains("[missing, see 1]"));
    assert_eq!(ran.out[1..], ["[missing, see 2]", "done"]);
    assert!(ran.report.contains("Nothing arrived on this channel"));
}

#[test]
fn what_follows_a_return_that_might_have_happened_is_missing() {
    let ran = goes(
        "maybe-returned",
        "to choose() {\n    first = 2;\n    when 1 / 0 > 0 { give back 0; }\n    total = 2;\n}\nto main() {\n    remember first = 1;\n    remember total = 1;\n    choose();\n    print(first);\n    print(total);\n}\n",
    );
    assert_eq!(ran.out, ["2", "[missing, see 1]"]);
}

#[test]
fn what_follows_a_complaint_that_might_have_happened_is_missing() {
    let ran = goes(
        "maybe-complained",
        "to main() {\n    remember gap = 1 / 0;\n    remember first = 1;\n    remember total = 1;\n    attempt safely {\n        first = 2;\n        when gap > 0 { complain \"no\"; }\n        total = 2;\n    } or reassure \"fine\";\n    print(first);\n    print(total);\n}\n",
    );
    assert_eq!(ran.out, ["2", "[missing, see 1]"]);
}

#[test]
fn a_name_introduced_after_all_can_be_set() {
    let ran = goes(
        "introduced-late",
        "to other() { remember x = 9; }\nto main() {\n    x = 1;\n    other();\n    x = 5;\n    print(x);\n    remember x = x;\n    x = 2;\n    print(x);\n}\n",
    );
    assert_eq!(ran.out.len(), 2);
    assert!(ran.out[0].starts_with("[missing"));
    assert_eq!(ran.out[1], "2");
}

#[test]
fn a_worker_that_does_not_finish_is_not_called_clean() {
    let ran = goes(
        "slow-worker",
        "worker w {\n    remember ch = makeChan();\n    chanRecvTimeout(ch, 4000);\n    print(1 / 0);\n}\nworker v { complain \"enough\"; }\nto main() { spawn worker w; spawn worker v; }\n",
    );
    assert!(!ran.report.contains("nothing was missing"));
    assert!(ran.report.contains("Worker w had not finished"));
    assert!(ran.report.contains("Worker v stopped early: enough"));
}

#[test]
fn a_channel_that_might_have_been_used_is_unknown() {
    let ran = goes(
        "maybe-received",
        "to main() {\n    remember ch = makeChan();\n    chanSend(ch, 1);\n    chanSend(ch, 2);\n    print(chanRecv(ch));\n    when 1 / 0 > 0 { chanRecv(ch); }\n    print(chanRecv(ch));\n}\n",
    );
    assert_eq!(ran.out, ["Okay(1)", "[missing, see 1]"]);
}

#[test]
fn a_loop_that_might_have_gone_on_also_ran_its_condition() {
    let ran = goes(
        "condition",
        "to tick() {\n    n = n + 1;\n    give back n < 3;\n}\nto main() {\n    remember n = 0;\n    while tick() { when 1 / 0 > 0 { break; } }\n    print(n);\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]"]);
}

#[test]
fn a_library_name_defined_again_still_lets_nothing_missing_through() {
    let ran = goes(
        "same-name",
        "to equal(a, b) { give back false; }\nto toString(a) { give back a; }\nto main() {\n    remember x = 1 / 0;\n    print(equal(x, x));\n    print(len(toString(x)));\n}\n",
    );
    assert_eq!(ran.out, ["[missing, see 1]", "[missing, see 1]"]);
}

#[test]
fn an_unreadable_function_value_does_not_end_the_function_around_it() {
    let ran = goes(
        "lambda",
        "to main() {\n    remember y = 1;\n    remember f = |$x| { y = 2; give back 1; };\n    print(y);\n    print(f);\n}\n",
    );
    assert_eq!(ran.out, ["1", "[missing, see 1]"]);
}
