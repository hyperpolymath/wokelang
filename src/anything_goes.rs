// SPDX-License-Identifier: MPL-2.0
// Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
//! `woke run --anything-goes`: run what can be run, and show what could not.
//!
//! The ordinary run stops at the first problem. This one keeps going, so that a
//! person can see their program do something. Three rules keep it honest:
//!
//! 1. *Nothing is guessed.* A step that fails gives a [`Value::Missing`], never a
//!    default. Zero is not a stand-in for "I do not know".
//! 2. *Missing is catching.* Anything worked out from a missing value is missing
//!    too, and remembers which problem it came from. That includes variables a
//!    skipped branch might have changed.
//! 3. *Consent is not relaxed.* Files, network and consent blocks stay shut.
//!    `complain` still stops the program, because it is the author speaking.
//!
//! [`Value::Missing`]: crate::interpreter::Value::Missing

use crate::ast::{Program, Span};
use crate::interpreter::Interpreter;
use crate::lexer::Lexer;
use crate::parser::{ParseError, Parser};
use crate::typechecker::TypeChecker;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard};

/// How deep calls may nest before the run stops.
pub const DEPTH_LIMIT: usize = 400;
/// How many turns a `while` loop may take while it is still meeting problems.
pub const TURNS_WITH_PROBLEMS: usize = 1000;
/// How many turns it may take once it has met any problem at all.
pub const TURNS_AFTER_A_PROBLEM: usize = 100_000;
/// How long to wait for a message before giving it up, in milliseconds.
pub const CHANNEL_WAIT_MS: i64 = 2000;
/// Stack for the run. The depth limit has to be reached before the stack ends.
const STACK_BYTES: usize = 512 * 1024 * 1024;

/// One problem, and everywhere it reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub what: String,
    pub span: Span,
    /// How many times it happened, for a problem inside a loop.
    pub times: usize,
    /// Where each statement affected by it starts.
    pub reached: BTreeSet<usize>,
}

/// The problems met so far. A problem's number is its place here, from 1.
#[derive(Debug, Clone, Default)]
pub struct Problems {
    pub list: Vec<Problem>,
}

impl Problems {
    /// Record a problem and return its number. The same problem in the same
    /// place keeps its number.
    pub fn note(&mut self, what: impl Into<String>, span: Span) -> usize {
        let what = what.into();
        if let Some(i) = self
            .list
            .iter()
            .position(|p| p.span == span && p.what == what)
        {
            self.list[i].times += 1;
            return i + 1;
        }
        self.list.push(Problem {
            what,
            span,
            times: 1,
            reached: BTreeSet::new(),
        });
        self.list.len()
    }

    /// Record that problems reached the statement starting at `at`.
    pub fn reach(&mut self, numbers: &BTreeSet<usize>, at: usize) {
        for n in numbers {
            if let Some(p) = self.list.get_mut(n - 1) {
                p.reached.insert(at);
            }
        }
    }
}

/// The problems of one program, shared by its main run and its workers.
#[derive(Debug, Clone, Default)]
pub struct SharedProblems(Arc<Mutex<Problems>>);

impl SharedProblems {
    pub fn new(problems: Problems) -> Self {
        Self(Arc::new(Mutex::new(problems)))
    }

    fn list(&self) -> MutexGuard<'_, Problems> {
        // A worker that crashed while noting a problem spoils nothing.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn note(&self, what: String, span: Span) -> usize {
        self.list().note(what, span)
    }

    pub fn reach(&self, numbers: &BTreeSet<usize>, at: usize) {
        self.list().reach(numbers, at);
    }

    pub fn so_far(&self) -> Problems {
        self.list().clone()
    }
}

/// What an anything-goes run found.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub problems: Problems,
    /// The type checker's objection, if any. The program was run anyway.
    pub type_note: Option<String>,
    /// Set if the run stopped early: `complain`, or calls nested too deep.
    pub stopped: Option<String>,
    /// Workers that did not finish, or stopped early.
    pub worker_notes: Vec<String>,
    /// Skipped consent blocks and similar.
    pub care_notes: Vec<String>,
}

impl Outcome {
    pub fn is_clean(&self) -> bool {
        self.problems.list.is_empty()
            && self.type_note.is_none()
            && self.stopped.is_none()
            && self.worker_notes.is_empty()
    }
}

/// Read a program, leaving out what cannot be read.
pub fn read(source: &str) -> (Program, Problems) {
    let mut problems = Problems::default();
    let (tokens, strays) = Lexer::new(source).tokenize_leniently();
    let strays = strays
        .into_iter()
        .map(|span| {
            let found = source.get(span.clone()).unwrap_or("?").to_string();
            let number = problems.note(format!("I could not read `{found}`"), span.clone());
            (span.start, number)
        })
        .collect();
    let program = Parser::new(tokens, source).parse_leniently(&mut problems, strays);
    (program, problems)
}

/// Describe a parse error in one line, without the coloured source excerpt.
pub fn describe(error: &ParseError) -> (String, Span) {
    let span = match error {
        ParseError::UnexpectedToken(_, s)
        | ParseError::UnexpectedEof(s)
        | ParseError::InvalidExpr(s) => s,
        ParseError::ExpectedToken { span, .. } => span,
    };
    let what = match error {
        ParseError::InvalidExpr(_) => {
            "Something is missing or out of place on this line".to_string()
        }
        other => other.to_string(),
    };
    (what, span.offset()..span.offset() + span.len())
}

/// Run a program as far as it will go. Printed output goes to stdout as usual.
pub fn run(source: &str) -> Outcome {
    let source = source.to_string();
    let run = std::thread::Builder::new()
        .stack_size(STACK_BYTES)
        .spawn(move || run_here(&source))
        .map(std::thread::JoinHandle::join);
    match run {
        Ok(Ok(outcome)) => outcome,
        _ => Outcome {
            problems: Problems::default(),
            type_note: None,
            stopped: Some(
                "WokeLang itself went wrong while running this. That is our bug, not yours"
                    .to_string(),
            ),
            worker_notes: Vec::new(),
            care_notes: Vec::new(),
        },
    }
}

fn run_here(source: &str) -> Outcome {
    let (program, problems) = read(source);
    // After a reading problem the checker would only object to the gaps.
    let type_note = if problems.list.is_empty() {
        TypeChecker::new()
            .check_program(&program)
            .err()
            .map(|e| e.to_string())
    } else {
        None
    };
    let mut interpreter = Interpreter::anything_goes(problems);
    let result = interpreter.run(&program);
    let worker_notes = interpreter.wait_for_workers(std::time::Duration::from_secs(2));
    let care_notes = interpreter
        .take_care_notices()
        .iter()
        .map(|n| n.to_string())
        .collect();
    let problems = interpreter.take_problems();
    // The run usually finds what the checker found, with a line number.
    let type_note = type_note.filter(|t| !problems.list.iter().any(|p| p.what.contains(t)));
    Outcome {
        problems,
        type_note,
        stopped: result.err().map(|e| e.message),
        worker_notes,
        care_notes,
    }
}

fn line_of(source: &str, at: usize) -> usize {
    1 + source.bytes().take(at).filter(|b| *b == b'\n').count()
}

/// The closing report, in plain words.
pub fn report(source: &str, outcome: &Outcome) -> String {
    let mut out = String::new();
    for note in &outcome.care_notes {
        out.push_str(note);
        out.push('\n');
    }
    if outcome.is_clean() {
        out.push_str("Everything ran, and nothing was missing.\n");
        return out;
    }
    out.push_str("Your program ran as far as it could. Here is what I could not do.\n");
    for (i, p) in outcome.problems.list.iter().enumerate() {
        let line = line_of(source, p.span.start);
        out.push_str(&format!("\n  {}. Line {line}: {}", i + 1, p.what));
        if p.times > 1 {
            out.push_str(&format!(" ({} times)", p.times));
        }
        out.push('\n');
        let lines: BTreeSet<usize> = p.reached.iter().map(|at| line_of(source, *at)).collect();
        if !lines.is_empty() {
            let lines: Vec<String> = lines.iter().map(usize::to_string).collect();
            let word = if lines.len() == 1 { "line" } else { "lines" };
            out.push_str(&format!("     It affected {word} {}.\n", lines.join(", ")));
        }
        out.push_str(&format!("     {}\n", crate::care::error_hint(&p.what)));
    }
    if let Some(t) = &outcome.type_note {
        out.push_str(&format!(
            "\n  The types do not all agree: {t}\n     I ran it anyway. An ordinary run would not have started.\n"
        ));
    }
    if let Some(s) = &outcome.stopped {
        out.push_str(&format!("\n  I stopped early: {s}\n"));
    }
    for note in &outcome.worker_notes {
        out.push_str(&format!("\n  {note}.\n"));
    }
    out.push_str(
        "\nNothing was guessed. Anything shown as [missing ...] comes from the numbered problem.\n",
    );
    out
}
