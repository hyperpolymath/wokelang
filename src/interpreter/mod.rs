// SPDX-License-Identifier: MPL-2.0
// Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
//! WokeLang Interpreter
//!
//! Tree-walking interpreter for executing WokeLang AST directly.

pub mod value;

pub use value::{CapturedEnv, ChannelHandle, Closure, Value};

use crate::anything_goes::{
    Problems, SharedProblems, CHANNEL_WAIT_MS, DEPTH_LIMIT, TURNS_AFTER_A_PROBLEM,
    TURNS_WITH_PROBLEMS,
};
use crate::ast::*;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

/// Interpreter runtime error
#[derive(Debug)]
pub struct RuntimeError {
    pub message: String,
}

impl RuntimeError {
    pub fn new(message: String) -> Self {
        RuntimeError { message }
    }
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Runtime error: {}", self.message)
    }
}

impl std::error::Error for RuntimeError {}

/// Environment for variable bindings
#[derive(Debug, Clone)]
pub struct Environment {
    bindings: HashMap<String, Value>,
    parent: Option<Rc<RefCell<Environment>>>,
    /// Names assigned to here but never introduced (anything-goes runs only).
    /// They stay missing: setting one again must not make a misspelling look
    /// like a variable.
    unintroduced: HashSet<String>,
}

impl Environment {
    pub fn new() -> Self {
        Self {
            bindings: HashMap::new(),
            parent: None,
            unintroduced: HashSet::new(),
        }
    }

    pub fn with_parent(parent: Rc<RefCell<Environment>>) -> Self {
        Self {
            bindings: HashMap::new(),
            parent: Some(parent),
            unintroduced: HashSet::new(),
        }
    }

    pub fn define(&mut self, name: String, value: Value) {
        self.unintroduced.remove(&name);
        self.bindings.insert(name, value);
    }

    /// Give a missing value to a name that was never introduced.
    fn define_unintroduced(&mut self, name: &str, value: Value) {
        self.define(name.to_string(), value);
        self.unintroduced.insert(name.to_string());
    }

    fn is_unintroduced(&self, name: &str) -> bool {
        if self.bindings.contains_key(name) {
            return self.unintroduced.contains(name);
        }
        match &self.parent {
            Some(parent) => parent.borrow().is_unintroduced(name),
            None => false,
        }
    }

    pub fn get(&self, name: &str) -> Option<Value> {
        if let Some(value) = self.bindings.get(name) {
            Some(value.clone())
        } else if let Some(parent) = &self.parent {
            parent.borrow().get(name)
        } else {
            None
        }
    }

    pub fn set(&mut self, name: &str, value: Value) -> Result<(), RuntimeError> {
        if self.bindings.contains_key(name) {
            self.bindings.insert(name.to_string(), value);
            Ok(())
        } else if let Some(parent) = &self.parent {
            parent.borrow_mut().set(name, value)
        } else {
            Err(RuntimeError {
                message: format!("Undefined variable: {}", name),
            })
        }
    }
}

impl Default for Environment {
    fn default() -> Self {
        Self::new()
    }
}

/// Control flow signal for handling returns, breaks, etc.
#[derive(Debug, Clone)]
enum ControlFlow {
    None,
    Break,
    Continue,
    Return(Value),
}

/// Pragma settings for interpreter behavior
#[derive(Debug, Clone)]
pub struct PragmaSettings {
    /// Enable/disable consent system checking (#care on/off)
    pub care: bool,
    /// Enable/disable strict mode (#strict on/off)
    pub strict: bool,
    /// Enable/disable verbose output (#verbose on/off)
    pub verbose: bool,
}

impl Default for PragmaSettings {
    fn default() -> Self {
        Self {
            care: true,     // Consent checking on by default
            strict: false,  // Lenient mode by default
            verbose: false, // Quiet by default
        }
    }
}

/// State for an anything-goes run (see `crate::anything_goes`).
#[derive(Debug, Default)]
struct AnythingGoes {
    /// Shared with the workers, so that a number means one problem everywhere.
    problems: SharedProblems,
    /// Above zero inside `attempt safely`, where the program handles its own
    /// problems and they must reach it.
    attempts: usize,
    /// Set by `complain`, and by calls nested too deep: stop, do not carry on.
    stopping: bool,
    depth: usize,
    /// A loop left because of a missing value: its problems.
    left_loop: Option<BTreeSet<usize>>,
    /// How often a problem has come up, and the number of the latest one.
    met: usize,
    latest: usize,
    /// A skipped branch would have returned: whether the rest of the function
    /// should have run is unknown.
    maybe_returned: Option<BTreeSet<usize>>,
    /// The same for a skipped `complain` and the rest of its `attempt`.
    maybe_complained: Option<BTreeSet<usize>>,
    /// The same for a skipped channel operation. Channels are shared under many
    /// names, so from then on what any of them holds is unknown.
    channels_unknown: Option<BTreeSet<usize>>,
    /// Each worker's name, and why it stopped early if it did.
    workers: Vec<(String, std::thread::JoinHandle<Option<String>>)>,
}

/// The interpreter
pub struct Interpreter {
    environment: Rc<RefCell<Environment>>,
    functions: HashMap<String, FunctionDef>,
    control_flow: ControlFlow,
    in_loop_context: bool, // Track whether we're inside a loop
    capabilities: crate::security::CapabilityRegistry,
    pragmas: PragmaSettings,
    care_notices: Vec<crate::care::CareNotice>,
    worker_defs: HashMap<String, Vec<Statement>>,
    stdlib: crate::stdlib::StdlibRegistry,
    /// Set for an anything-goes run; `None` for an ordinary one.
    goes: Option<AnythingGoes>,
}

impl Interpreter {
    pub fn new() -> Self {
        Self {
            environment: Rc::new(RefCell::new(Environment::new())),
            functions: HashMap::new(),
            control_flow: ControlFlow::None,
            in_loop_context: false,
            capabilities: crate::security::CapabilityRegistry::new(),
            pragmas: PragmaSettings::default(),
            care_notices: Vec::new(),
            worker_defs: HashMap::new(),
            stdlib: crate::stdlib::StdlibRegistry::new(),
            goes: None,
        }
    }

    /// An interpreter that carries on past problems. Permissions are refused
    /// rather than asked for, whatever the program's pragmas say.
    pub fn anything_goes(problems: Problems) -> Self {
        Self::anything_goes_sharing(SharedProblems::new(problems))
    }

    fn anything_goes_sharing(problems: SharedProblems) -> Self {
        let mut interpreter = Self::new();
        interpreter.capabilities.set_interactive(false);
        interpreter.capabilities.set_default_consent(false);
        interpreter.goes = Some(AnythingGoes {
            problems,
            ..AnythingGoes::default()
        });
        interpreter
    }

    /// Take the problems found by an anything-goes run.
    pub fn take_problems(&mut self) -> Problems {
        self.goes
            .as_ref()
            .map(|g| g.problems.so_far())
            .unwrap_or_default()
    }

    /// Whether to turn this failure into a missing value and carry on.
    fn carries_on(&self) -> bool {
        matches!(&self.goes, Some(g) if g.attempts == 0 && !g.stopping)
    }

    fn note(&mut self, what: String, span: &Span) -> BTreeSet<usize> {
        match &mut self.goes {
            Some(g) => {
                let number = g.problems.note(what, span.clone());
                g.met += 1;
                g.latest = number;
                BTreeSet::from([number])
            }
            None => BTreeSet::new(),
        }
    }

    /// Give workers a moment to finish, so that their problems are seen. Says
    /// which of them did not finish, or stopped early.
    pub fn wait_for_workers(&mut self, at_most: std::time::Duration) -> Vec<String> {
        let started = std::time::Instant::now();
        let workers = match &mut self.goes {
            Some(g) => std::mem::take(&mut g.workers),
            None => Vec::new(),
        };
        while workers.iter().any(|(_, w)| !w.is_finished()) && started.elapsed() < at_most {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let mut notes = Vec::new();
        for (name, worker) in workers {
            if !worker.is_finished() {
                notes.push(format!(
                    "Worker {name} had not finished, and I stopped waiting for it. It may have had problems that are not listed"
                ));
                continue;
            }
            match worker.join() {
                Ok(None) => {}
                Ok(Some(why)) => notes.push(format!("Worker {name} stopped early: {why}")),
                Err(_) => notes.push(format!(
                    "WokeLang itself went wrong in worker {name}. That is our bug, not yours"
                )),
            }
        }
        notes
    }

    fn problems_met(&self) -> usize {
        self.goes.as_ref().map_or(0, |g| g.met)
    }

    /// Record that a value's problems reached the statement at `span`.
    fn reach(&mut self, value: &Value, span: &Span) {
        if let Some(g) = &mut self.goes {
            g.problems.reach(&value.missing(), span.start);
        }
    }

    /// The missing value that follows from these operands, if any is missing.
    fn follows(&self, operands: &[&Value]) -> Option<Value> {
        self.goes.as_ref()?;
        let numbers: BTreeSet<usize> = operands.iter().flat_map(|v| v.missing()).collect();
        (!numbers.is_empty()).then_some(Value::Missing(numbers))
    }

    /// Statements were not run because of `numbers`: mark everything they could
    /// have changed as missing, so that no stale value looks sound.
    fn skip(&mut self, statements: &[Statement], numbers: &BTreeSet<usize>) {
        self.skip_all(&[statements], numbers);
    }

    /// The same for branches of which any one might have run. They are looked at
    /// together: that one of them returns says nothing about the others.
    fn skip_all(&mut self, branches: &[&[Statement]], numbers: &BTreeSet<usize>) {
        let effects = self.mark(branches, numbers, true);
        if let Some(g) = &mut self.goes {
            if effects.returns {
                g.maybe_returned = Some(numbers.clone());
            }
            if effects.complains && g.attempts > 0 {
                g.maybe_complained
                    .get_or_insert_with(BTreeSet::new)
                    .extend(numbers);
            }
        }
        if effects.returns {
            self.control_flow = ControlFlow::Return(Value::Missing(numbers.clone()));
        } else if effects.leaves_loop && self.in_loop_context {
            self.control_flow = ControlFlow::Break;
            if let Some(g) = &mut self.goes {
                g.left_loop = Some(numbers.clone());
            }
        }
    }

    /// Mark what these statements could set as missing. `own` is as for `Effects`.
    fn mark(&mut self, branches: &[&[Statement]], numbers: &BTreeSet<usize>, own: bool) -> Effects {
        let mut effects = Effects::default();
        for statements in branches {
            effects.of_statements(statements, &self.functions, own);
        }
        let mut environment = self.environment.borrow_mut();
        for name in &effects.declares {
            environment.define(name.clone(), Value::Missing(numbers.clone()));
        }
        for name in &effects.assigns {
            // It might not have been set, so what it already lacked still counts.
            let before = environment.get(name).map(|v| v.missing());
            let all = &before.unwrap_or_default() | numbers;
            // Unknown names belong to a function that never ran.
            let _ = environment.set(name, Value::Missing(all));
        }
        drop(environment);
        if let (true, Some(g)) = (effects.channels, &mut self.goes) {
            g.channels_unknown
                .get_or_insert_with(BTreeSet::new)
                .extend(numbers);
        }
        effects
    }

    /// If a loop was left because of a missing value, how many turns it would
    /// have taken is unknown, so what its body sets is missing.
    /// The same goes for what its condition sets, by calling something.
    fn after_loop(&mut self, condition: Option<&Spanned<Expr>>, body: &[Statement]) {
        let left = self.goes.as_mut().and_then(|g| g.left_loop.take());
        if let Some(numbers) = left {
            let in_loop = std::mem::replace(&mut self.in_loop_context, false);
            let condition = condition.map(|c| Statement::Expression(c.clone()));
            self.skip_all(&[condition.as_slice(), body], &numbers);
            self.in_loop_context = in_loop;
        }
    }

    /// Whether a call reaches a function in the program. Built-in and library
    /// functions come first, even when the program defines the same name.
    fn is_the_persons_own(&self, name: &str) -> bool {
        self.functions.contains_key(name)
            && !self.stdlib.has(name)
            && !matches!(name, "toString" | "Oops")
    }

    /// Receive a message, but do not wait for ever for one that a skipped
    /// statement would have sent.
    fn receive_or_give_up(&mut self, mut args: Vec<Value>) -> Result<Value, RuntimeError> {
        if args.len() == 1 {
            args.push(Value::Int(CHANNEL_WAIT_MS));
        }
        match crate::stdlib::chan::recv_timeout(&args, &mut self.capabilities) {
            Ok(Value::Oops(why)) if why == "timeout" => Err(RuntimeError::new(
                "Nothing arrived on this channel, so I stopped waiting".to_string(),
            )),
            other => other.map_err(|e| RuntimeError::new(format!("Stdlib error: {e}"))),
        }
    }

    fn enter_call(&mut self, name: &str) -> Result<(), RuntimeError> {
        if let Some(g) = &mut self.goes {
            g.depth += 1;
            if g.depth > DEPTH_LIMIT {
                g.stopping = true;
                return Err(RuntimeError::new(format!(
                    "{name} called itself, directly or through others, more than {DEPTH_LIMIT} times"
                )));
            }
        }
        Ok(())
    }

    fn leave_call(&mut self) {
        if let Some(g) = &mut self.goes {
            g.depth = g.depth.saturating_sub(1);
        }
    }

    /// Supportive notices produced by care mode during the latest run.
    pub fn care_notices(&self) -> &[crate::care::CareNotice] {
        &self.care_notices
    }

    /// Take supportive care notices, leaving the interpreter ready to reuse.
    pub fn take_care_notices(&mut self) -> Vec<crate::care::CareNotice> {
        std::mem::take(&mut self.care_notices)
    }

    /// Run a program
    pub fn run(&mut self, program: &Program) -> Result<Value, RuntimeError> {
        // Process pragmas and collect functions
        for item in &program.items {
            match item {
                TopLevelItem::Pragma(pragma) => {
                    // Update pragma settings
                    match pragma.directive {
                        crate::ast::PragmaDirective::Care => {
                            // An anything-goes run never grants by default.
                            self.pragmas.care = pragma.enabled || self.goes.is_some();
                            if self.pragmas.verbose {
                                println!(
                                    "[pragma] consent checking: {}",
                                    if pragma.enabled { "ON" } else { "OFF" }
                                );
                            }
                        }
                        crate::ast::PragmaDirective::Strict => {
                            self.pragmas.strict = pragma.enabled;
                            if self.pragmas.verbose {
                                println!(
                                    "[pragma] strict mode: {}",
                                    if pragma.enabled { "ON" } else { "OFF" }
                                );
                            }
                        }
                        crate::ast::PragmaDirective::Verbose => {
                            self.pragmas.verbose = pragma.enabled;
                            println!(
                                "[pragma] verbose output: {}",
                                if pragma.enabled { "ON" } else { "OFF" }
                            );
                        }
                    }
                }
                TopLevelItem::Function(func) => {
                    self.functions.insert(func.name.clone(), func.clone());
                }
                TopLevelItem::WorkerDef(worker) => {
                    // Store worker definition for later spawning
                    self.worker_defs
                        .insert(worker.name.clone(), worker.body.clone());
                    if self.pragmas.verbose {
                        println!("[worker] Registered worker: {}", worker.name);
                    }
                }
                _ => {
                    // Other top-level items will be handled as needed
                }
            }
        }

        // Execute main function if it exists
        if let Some(main_func) = self.functions.get("main").cloned() {
            self.execute_function(&main_func, vec![])
        } else {
            if self.goes.is_some() {
                let what = "There is no `to main() { ... }`, so there was nothing to start";
                self.note(what.to_string(), &(0..0));
            }
            Ok(Value::Unit)
        }
    }

    /// Execute a function
    fn execute_function(
        &mut self,
        func: &FunctionDef,
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        self.enter_call(&func.name)?;
        let result = self.execute_function_body(func, args);
        self.leave_call();
        result
    }

    fn execute_function_body(
        &mut self,
        func: &FunctionDef,
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        // Create new scope
        let new_env = Rc::new(RefCell::new(Environment::with_parent(Rc::clone(
            &self.environment,
        ))));
        let old_env = std::mem::replace(&mut self.environment, new_env);

        // Bind parameters
        if func.params.len() != args.len() {
            return Err(RuntimeError {
                message: format!(
                    "Function {} expects {} arguments, got {}",
                    func.name,
                    func.params.len(),
                    args.len()
                ),
            });
        }

        for (param, arg) in func.params.iter().zip(args.iter()) {
            self.environment
                .borrow_mut()
                .define(param.name.clone(), arg.clone());
        }

        // Execute function body
        let mut result = Value::Unit;
        for (i, stmt) in func.body.iter().enumerate() {
            result = self.execute_statement(stmt)?;

            // Check for return
            if let ControlFlow::Return(val) = &self.control_flow {
                result = val.clone();
                self.control_flow = ControlFlow::None;
                let maybe = self.goes.as_mut().and_then(|g| g.maybe_returned.take());
                if let Some(numbers) = maybe {
                    self.mark(&[&func.body[i..]], &numbers, false);
                }
                break;
            }
        }

        // Restore environment
        self.environment = old_env;

        Ok(result)
    }

    /// Execute a statement
    fn execute_statement(&mut self, stmt: &Statement) -> Result<Value, RuntimeError> {
        if self.goes.is_none() {
            return self.execute_statement_exactly(stmt);
        }
        let environment = Rc::clone(&self.environment);
        match self.execute_statement_exactly(stmt) {
            Err(error) if self.carries_on() => {
                self.environment = environment;
                let numbers = self.note(error.message, &stmt.span());
                if !matches!(stmt, Statement::Break(_) | Statement::Continue(_)) {
                    self.skip(std::slice::from_ref(stmt), &numbers);
                }
                if let Statement::Assignment(a) = stmt {
                    // The name was never introduced. Introduce it, as missing.
                    self.environment
                        .borrow_mut()
                        .define_unintroduced(&a.target, Value::Missing(numbers.clone()));
                }
                Ok(Value::Missing(numbers))
            }
            other => other,
        }
    }

    fn execute_statement_exactly(&mut self, stmt: &Statement) -> Result<Value, RuntimeError> {
        match stmt {
            Statement::VarDecl(var_decl) => {
                let value = self.eval_expr(&var_decl.value)?;
                self.reach(&value, &var_decl.span);
                self.environment
                    .borrow_mut()
                    .define(var_decl.name.clone(), value);
                Ok(Value::Unit)
            }

            Statement::Assignment(assignment) => {
                let value = self.eval_expr(&assignment.value)?;
                self.reach(&value, &assignment.span);
                if self
                    .environment
                    .borrow()
                    .is_unintroduced(&assignment.target)
                {
                    return Err(RuntimeError::new(format!(
                        "Undefined variable: {}",
                        assignment.target
                    )));
                }
                self.environment
                    .borrow_mut()
                    .set(&assignment.target, value)?;
                Ok(Value::Unit)
            }

            Statement::Return(return_stmt) => {
                let value = self.eval_expr(&return_stmt.value)?;
                self.reach(&value, &return_stmt.span);
                self.control_flow = ControlFlow::Return(value.clone());
                Ok(value)
            }

            Statement::Conditional(conditional) => {
                let condition = self.eval_expr(&conditional.condition)?;
                if let Value::Missing(numbers) = &condition {
                    // Neither branch: choosing one would be a guess.
                    self.reach(&condition, &conditional.span);
                    let otherwise = conditional.else_branch.as_deref().unwrap_or(&[]);
                    self.skip_all(&[&conditional.then_branch, otherwise], numbers);
                    return Ok(condition);
                }

                if condition.is_truthy() {
                    let mut result = Value::Unit;
                    for stmt in &conditional.then_branch {
                        result = self.execute_statement(stmt)?;
                        if !matches!(self.control_flow, ControlFlow::None) {
                            return Ok(result);
                        }
                    }
                    Ok(result)
                } else if let Some(else_branch) = &conditional.else_branch {
                    let mut result = Value::Unit;
                    for stmt in else_branch {
                        result = self.execute_statement(stmt)?;
                        if !matches!(self.control_flow, ControlFlow::None) {
                            return Ok(result);
                        }
                    }
                    Ok(result)
                } else {
                    Ok(Value::Unit)
                }
            }

            Statement::Loop(loop_stmt) => {
                let count = self.eval_expr(&loop_stmt.count)?;
                if let Value::Missing(numbers) = &count {
                    self.reach(&count, &loop_stmt.span);
                    if let Some(g) = &mut self.goes {
                        g.left_loop = Some(numbers.clone());
                    }
                    self.after_loop(None, &loop_stmt.body);
                    return Ok(count);
                }
                let iterations = match count {
                    Value::Int(n) if n >= 0 => n as usize,
                    Value::Int(n) => {
                        return Err(RuntimeError {
                            message: format!("Loop count must be non-negative, got {}", n),
                        })
                    }
                    _ => {
                        return Err(RuntimeError {
                            message: "Loop count must be an integer".to_string(),
                        })
                    }
                };

                let mut result = Value::Unit;
                self.in_loop_context = true;
                for _ in 0..iterations {
                    for stmt in &loop_stmt.body {
                        result = self.execute_statement(stmt)?;
                        match self.control_flow {
                            ControlFlow::Break => {
                                self.control_flow = ControlFlow::None;
                                self.after_loop(None, &loop_stmt.body);
                                return Ok(result);
                            }
                            ControlFlow::Continue => {
                                self.control_flow = ControlFlow::None;
                                break; // Break inner statement loop to continue outer iteration
                            }
                            ControlFlow::Return(_) => return Ok(result),
                            ControlFlow::None => {}
                        }
                    }
                }
                self.in_loop_context = false;
                Ok(result)
            }

            Statement::While(while_loop) => {
                let mut result = Value::Unit;
                self.in_loop_context = true;
                let mut turns = 0usize;
                let at_start = self.problems_met();
                let mut met = at_start;
                loop {
                    // Carrying on past a problem can turn a loop that would have
                    // failed into one that never ends. If it is still meeting
                    // problems after this many turns, leave it. If it met one
                    // earlier (a misspelt `break`, say), allow it many more.
                    let now = self.problems_met();
                    if (turns >= TURNS_WITH_PROBLEMS && now > met)
                        || (turns >= TURNS_AFTER_A_PROBLEM && now > at_start)
                    {
                        let numbers = BTreeSet::from([self.goes.as_ref().map_or(1, |g| g.latest)]);
                        if let Some(g) = &mut self.goes {
                            g.problems.reach(&numbers, while_loop.span.start);
                            g.left_loop = Some(numbers.clone());
                        }
                        self.after_loop(Some(&while_loop.condition), &while_loop.body);
                        self.in_loop_context = false;
                        return Ok(Value::Missing(numbers));
                    }
                    met = self.problems_met();
                    turns += 1;
                    let condition = self.eval_expr(&while_loop.condition)?;
                    if let Value::Missing(numbers) = &condition {
                        self.reach(&condition, &while_loop.span);
                        if let Some(g) = &mut self.goes {
                            g.left_loop = Some(numbers.clone());
                        }
                        self.after_loop(Some(&while_loop.condition), &while_loop.body);
                        self.in_loop_context = false;
                        return Ok(condition);
                    }
                    if !condition.is_truthy() {
                        break;
                    }

                    for stmt in &while_loop.body {
                        result = self.execute_statement(stmt)?;
                        match self.control_flow {
                            ControlFlow::Break => {
                                self.control_flow = ControlFlow::None;
                                self.after_loop(Some(&while_loop.condition), &while_loop.body);
                                return Ok(result);
                            }
                            ControlFlow::Continue => {
                                self.control_flow = ControlFlow::None;
                                break; // Break inner statement loop to re-evaluate while condition
                            }
                            ControlFlow::Return(_) => return Ok(result),
                            ControlFlow::None => {}
                        }
                    }
                }
                self.in_loop_context = false;
                Ok(result)
            }

            Statement::Break(_) => {
                if !self.in_loop_context {
                    return Err(RuntimeError::new(
                        "break statement used outside of loop context".to_string(),
                    ));
                }
                self.control_flow = ControlFlow::Break;
                Ok(Value::Unit)
            }

            Statement::Continue(_) => {
                if !self.in_loop_context {
                    return Err(RuntimeError::new(
                        "continue statement used outside of loop context".to_string(),
                    ));
                }
                self.control_flow = ControlFlow::Continue;
                Ok(Value::Unit)
            }

            Statement::AttemptBlock(attempt) => {
                // Execute attempt block, catching errors
                let mut result = Value::Unit;
                let mut had_error = false;
                let environment = Rc::clone(&self.environment);
                let depth = self.goes.as_ref().map_or(0, |g| g.depth);
                // An outer `attempt` keeps its own.
                let outer = self.goes.as_mut().and_then(|g| g.maybe_complained.take());
                let mut uncertain_from = None;

                for (i, stmt) in attempt.body.iter().enumerate() {
                    if let Some(g) = &mut self.goes {
                        g.attempts += 1;
                    }
                    let outcome = self.execute_statement(stmt);
                    if let Some(g) = &mut self.goes {
                        g.attempts -= 1;
                        if g.maybe_complained.is_some() {
                            uncertain_from.get_or_insert(i);
                        }
                    }
                    match outcome {
                        Ok(val) => result = val,
                        Err(_err) => {
                            had_error = true;
                            if let Some(g) = &mut self.goes {
                                g.stopping = false;
                                g.depth = depth;
                                self.environment = Rc::clone(&environment);
                            }
                            // Use reassurance message
                            result = Value::Oops(attempt.reassurance.clone());
                            break;
                        }
                    }
                    if !matches!(self.control_flow, ControlFlow::None) {
                        break;
                    }
                }

                let maybe = match &mut self.goes {
                    Some(g) => std::mem::replace(&mut g.maybe_complained, outer),
                    None => None,
                };
                if let (Some(numbers), Some(from)) = (maybe, uncertain_from) {
                    self.mark(&[&attempt.body[from..]], &numbers, true);
                    if let ControlFlow::Return(value) = &self.control_flow {
                        let all = &value.missing() | &numbers;
                        self.control_flow = ControlFlow::Return(Value::Missing(all));
                        if let Some(g) = &mut self.goes {
                            g.maybe_returned.get_or_insert(numbers.clone());
                        }
                    }
                    return Ok(Value::Missing(numbers));
                }
                if !matches!(self.control_flow, ControlFlow::None) {
                    return Ok(result);
                }

                if !had_error {
                    result = Value::Okay(Box::new(result));
                }
                Ok(result)
            }

            Statement::ConsentBlock(consent) => {
                // Parse permission string into capability
                let capability = self.parse_capability(&consent.permission);

                // Check if capability is granted (or request it if #care is enabled)
                let has_permission = if self.pragmas.care {
                    // Care mode: check capability
                    match self.capabilities.request("main", &capability) {
                        Ok(()) => true,
                        Err(_e) => {
                            // Care still denies by default, but it explains
                            // itself kindly instead of silently skipping or
                            // presenting the developer with a blunt refusal.
                            self.care_notices.push(crate::care::CareNotice::consent_skipped(
                                &consent.permission,
                            ));
                            false
                        }
                    }
                } else {
                    // Care mode off: auto-grant
                    if self.pragmas.verbose {
                        println!("[consent] Care mode off, auto-granting: {}", capability);
                    }
                    self.capabilities.grant("main", capability.clone(), "auto");
                    true
                };

                if has_permission {
                    let mut result = Value::Unit;
                    for stmt in &consent.body {
                        result = self.execute_statement(stmt)?;
                        if !matches!(self.control_flow, ControlFlow::None) {
                            return Ok(result);
                        }
                    }
                    Ok(result)
                } else {
                    // Permission was not granted: skip the block and keep
                    // the program moving. The care notice recorded above
                    // explains what happened and how to proceed safely.
                    Ok(Value::Unit)
                }
            }

            Statement::Expression(expr) => self.eval_expr(expr),

            Statement::WorkerSpawn(worker_spawn) => {
                let worker_name = &worker_spawn.worker_name;

                // Get worker definition
                let worker_body = self
                    .worker_defs
                    .get(worker_name)
                    .ok_or_else(|| RuntimeError {
                        message: format!("Undefined worker: {}", worker_name),
                    })?
                    .clone();

                if self.pragmas.verbose {
                    println!("[worker] Spawning worker: {}", worker_name);
                }

                let worker_name_clone = worker_name.clone();
                let verbose = self.pragmas.verbose;
                let problems = self.goes.as_ref().map(|g| g.problems.clone());

                // Workers execute in background threads
                // For message passing, users should create channels in the main scope
                // and pass them to workers as needed (channels are designed for this)
                let handle = std::thread::spawn(move || {
                    // Create new interpreter for this worker
                    let mut worker_interp = match problems {
                        Some(problems) => Interpreter::anything_goes_sharing(problems),
                        None => Interpreter::new(),
                    };
                    worker_interp.pragmas.verbose = verbose;

                    if verbose {
                        println!("[worker {}] Started", worker_name_clone);
                    }

                    // Execute worker body statements
                    for stmt in &worker_body {
                        match worker_interp.execute_statement(stmt) {
                            Ok(_) => {}
                            Err(e) => {
                                eprintln!("[worker {}] Error: {}", worker_name_clone, e.message);
                                return Some(e.message);
                            }
                        }
                    }

                    if verbose {
                        println!("[worker {}] Finished", worker_name_clone);
                    }
                    None
                });

                if let Some(g) = &mut self.goes {
                    g.workers.push((worker_name.clone(), handle));
                }

                // Return Unit - workers communicate via shared channels created in main scope
                Ok(Value::Unit)
            }

            Statement::SendMessage(send) => Err(RuntimeError::new(format!(
                "Worker-addressed message passing is not implemented: cannot `send` to worker '{}'. \
                 Use a channel created in the main scope and pass it to the worker instead.",
                send.target
            ))),

            Statement::ReceiveMessage(recv) => Err(RuntimeError::new(format!(
                "Worker-addressed message passing is not implemented: cannot `receive` from worker '{}'. \
                 Use a channel created in the main scope and pass it to the worker instead.",
                recv.source
            ))),

            Statement::AwaitWorker(await_worker) => Err(RuntimeError::new(format!(
                "Awaiting a worker by name is not implemented: cannot `await` worker '{}'. \
                 Workers run detached; synchronise via a channel created in the main scope.",
                await_worker.worker_name
            ))),

            Statement::CancelWorker(cancel) => Err(RuntimeError::new(format!(
                "Cancelling a worker by name is not implemented: cannot `cancel` worker '{}'. \
                 Workers run detached and cannot currently be cancelled.",
                cancel.worker_name
            ))),

            Statement::Complain(complain) => {
                // The author chose to stop here, so even an anything-goes run does.
                if let Some(g) = &mut self.goes {
                    g.stopping = true;
                }
                Err(RuntimeError {
                    message: complain.message.clone(),
                })
            }

            Statement::EmoteAnnotated(emote) => {
                // Execute the underlying statement, ignoring the emote annotation
                self.execute_statement(&emote.statement)
            }

            Statement::Decide(decide) => {
                let value = self.eval_expr(&decide.scrutinee)?;
                if let Some(Value::Missing(numbers)) = self.follows(&[&value]) {
                    self.reach(&value, &decide.span);
                    let arms: Vec<&[Statement]> =
                        decide.arms.iter().map(|arm| arm.body.as_slice()).collect();
                    self.skip_all(&arms, &numbers);
                    return Ok(Value::Missing(numbers));
                }

                // Try each pattern
                for arm in &decide.arms {
                    if self.pattern_matches(&arm.pattern, &value)? {
                        let mut result = Value::Unit;
                        for stmt in &arm.body {
                            result = self.execute_statement(stmt)?;
                            if !matches!(self.control_flow, ControlFlow::None) {
                                return Ok(result);
                            }
                        }
                        return Ok(result);
                    }
                }

                Err(RuntimeError {
                    message: "No pattern matched in decide statement".to_string(),
                })
            }
        }
    }

    /// Evaluate an expression
    fn eval_expr(&mut self, expr: &Spanned<Expr>) -> Result<Value, RuntimeError> {
        if self.goes.is_none() {
            return self.eval_expr_exactly(expr);
        }
        let environment = Rc::clone(&self.environment);
        match self.eval_expr_exactly(expr) {
            Err(error) if self.carries_on() => {
                self.environment = environment;
                Ok(Value::Missing(self.note(error.message, &expr.span)))
            }
            other => other,
        }
    }

    fn eval_expr_exactly(&mut self, expr: &Spanned<Expr>) -> Result<Value, RuntimeError> {
        match &expr.node {
            Expr::Literal(lit) => Ok(self.eval_literal(lit)),

            Expr::Identifier(name) => {
                // The parser's mark for something it could not read. No name
                // that a person can write starts with `?`.
                if let Some(number) = name.strip_prefix('?').and_then(|n| n.parse().ok()) {
                    if let Some(g) = &mut self.goes {
                        g.met += 1;
                        g.latest = number;
                    }
                    return Ok(Value::Missing(BTreeSet::from([number])));
                }
                self.environment
                    .borrow()
                    .get(name)
                    .ok_or_else(|| RuntimeError {
                        message: format!("Undefined variable: {}", name),
                    })
            }

            Expr::Binary(op, left, right) => {
                let left_val = self.eval_expr(left)?;
                let right_val = self.eval_expr(right)?;
                if let Some(missing) = self.follows(&[&left_val, &right_val]) {
                    return Ok(missing);
                }
                if self.goes.is_some() && too_big(*op, &left_val, &right_val) {
                    return Err(RuntimeError::new(format!(
                        "{left_val} and {right_val} give a number too big to hold"
                    )));
                }
                self.eval_binary_op(*op, left_val, right_val)
            }

            Expr::Unary(op, operand) => {
                let val = self.eval_expr(operand)?;
                if let Some(missing) = self.follows(&[&val]) {
                    return Ok(missing);
                }
                if self.goes.is_some() && matches!((op, &val), (UnaryOp::Neg, Value::Int(i64::MIN)))
                {
                    return Err(RuntimeError::new(
                        "That number is too big to hold".to_string(),
                    ));
                }
                self.eval_unary_op(*op, val)
            }

            Expr::Call(func_name, args) => {
                let arg_vals: Result<Vec<_>, _> =
                    args.iter().map(|arg| self.eval_expr(arg)).collect();
                let arg_vals = arg_vals?;

                // The library never sees a missing value: it could write one to
                // a file. Functions the person wrote do, and it flows through.
                let shows = matches!(func_name.as_str(), "print" | "printInline" | "Okay");
                if shows {
                    for arg in &arg_vals {
                        self.reach(arg, &expr.span);
                    }
                } else if !self.is_the_persons_own(func_name) {
                    let sends = matches!(func_name.as_str(), "chanSend" | "std.chan.send");
                    // A message stays inside the program, so a missing one is
                    // sent on. Dropping it would leave the receiver waiting.
                    let args: Vec<&Value> = arg_vals
                        .iter()
                        .take(if sends { 1 } else { arg_vals.len() })
                        .collect();
                    if let Some(missing) = self.follows(&args) {
                        return Ok(missing);
                    }
                }

                let unknown = self.goes.as_ref().and_then(|g| g.channels_unknown.as_ref());
                if let (Some(numbers), true) = (unknown, uses_channel(func_name)) {
                    return Ok(Value::Missing(numbers.clone()));
                }

                // Check for built-in functions first
                match func_name.as_str() {
                    "print" => {
                        if arg_vals.len() != 1 {
                            return Err(RuntimeError {
                                message: format!(
                                    "print expects 1 argument, got {}",
                                    arg_vals.len()
                                ),
                            });
                        }
                        println!("{}", self.value_to_string(&arg_vals[0]));
                        return Ok(Value::Unit);
                    }
                    "printInline" => {
                        if arg_vals.len() != 1 {
                            return Err(RuntimeError {
                                message: format!(
                                    "printInline expects 1 argument, got {}",
                                    arg_vals.len()
                                ),
                            });
                        }
                        print!("{}", self.value_to_string(&arg_vals[0]));
                        use std::io::Write;
                        std::io::stdout().flush().ok();
                        return Ok(Value::Unit);
                    }
                    "toString" => {
                        if arg_vals.len() != 1 {
                            return Err(RuntimeError {
                                message: format!(
                                    "toString expects 1 argument, got {}",
                                    arg_vals.len()
                                ),
                            });
                        }
                        return Ok(Value::String(self.value_to_string(&arg_vals[0])));
                    }
                    "Okay" => {
                        if arg_vals.len() != 1 {
                            return Err(RuntimeError {
                                message: format!("Okay expects 1 argument, got {}", arg_vals.len()),
                            });
                        }
                        return Ok(Value::Okay(Box::new(arg_vals[0].clone())));
                    }
                    "Oops" => {
                        if arg_vals.len() != 1 {
                            return Err(RuntimeError {
                                message: format!("Oops expects 1 argument, got {}", arg_vals.len()),
                            });
                        }
                        // Oops takes a String error message
                        let msg = self.value_to_string(&arg_vals[0]);
                        return Ok(Value::Oops(msg));
                    }
                    _ => {}
                }

                let receives = matches!(func_name.as_str(), "chanRecv" | "std.chan.recv");
                if self.goes.is_some() && receives {
                    return self.receive_or_give_up(arg_vals);
                }

                // Check stdlib functions
                if self.stdlib.has(func_name) {
                    return self
                        .stdlib
                        .call(func_name, &arg_vals, &mut self.capabilities)
                        .map_err(|e| RuntimeError {
                            message: format!("Stdlib error: {}", e),
                        });
                }

                // Check user-defined functions
                if let Some(func) = self.functions.get(func_name).cloned() {
                    self.execute_function(&func, arg_vals)
                } else {
                    Err(RuntimeError {
                        message: format!("Undefined function: {}", func_name),
                    })
                }
            }

            Expr::CallExpr(callee, args) => {
                let func_val = self.eval_expr(callee)?;
                let arg_vals: Result<Vec<_>, _> =
                    args.iter().map(|arg| self.eval_expr(arg)).collect();
                let arg_vals = arg_vals?;

                match func_val {
                    Value::Missing(numbers) => Ok(Value::Missing(numbers)),
                    Value::Function(closure) => self.execute_closure(&closure, arg_vals),
                    _ => Err(RuntimeError {
                        message: format!("Cannot call non-function value: {:?}", func_val),
                    }),
                }
            }

            Expr::Array(elements) => {
                let vals: Result<Vec<_>, _> = elements.iter().map(|e| self.eval_expr(e)).collect();
                Ok(Value::Array(vals?))
            }

            Expr::Index(array, index) => {
                let array_val = self.eval_expr(array)?;
                let index_val = self.eval_expr(index)?;

                match (array_val, index_val) {
                    (Value::Missing(a), Value::Missing(b)) => Ok(Value::Missing(&a | &b)),
                    (Value::Missing(a), _) | (_, Value::Missing(a)) => Ok(Value::Missing(a)),
                    (Value::Array(arr), Value::Int(idx)) => {
                        if idx < 0 || idx as usize >= arr.len() {
                            Err(RuntimeError {
                                message: format!(
                                    "Index {} out of bounds (length {})",
                                    idx,
                                    arr.len()
                                ),
                            })
                        } else {
                            Ok(arr[idx as usize].clone())
                        }
                    }
                    (Value::String(s), Value::Int(idx)) => {
                        let chars: Vec<char> = s.chars().collect();
                        if idx < 0 || idx as usize >= chars.len() {
                            Err(RuntimeError {
                                message: format!(
                                    "Index {} out of bounds (length {})",
                                    idx,
                                    chars.len()
                                ),
                            })
                        } else {
                            Ok(Value::String(chars[idx as usize].to_string()))
                        }
                    }
                    (arr, idx) => Err(RuntimeError {
                        message: format!("Cannot index {:?} with {:?}", arr, idx),
                    }),
                }
            }

            Expr::Okay(val) => {
                let inner = self.eval_expr(val)?;
                Ok(Value::Okay(Box::new(inner)))
            }

            Expr::Oops(val) => {
                let inner = self.eval_expr(val)?;
                match inner {
                    Value::Missing(numbers) => Ok(Value::Missing(numbers)),
                    Value::String(s) => Ok(Value::Oops(s)),
                    _ => Err(RuntimeError {
                        message: "Oops requires a string message".to_string(),
                    }),
                }
            }

            Expr::Unwrap(val) => {
                let inner = self.eval_expr(val)?;
                match inner {
                    Value::Missing(numbers) => Ok(Value::Missing(numbers)),
                    Value::Okay(v) => Ok(*v),
                    Value::Oops(msg) => Err(RuntimeError { message: msg }),
                    _ => Err(RuntimeError {
                        message: "Cannot unwrap non-Result value".to_string(),
                    }),
                }
            }

            Expr::FieldAccess(record_expr, field_name) => {
                let record_val = self.eval_expr(record_expr)?;

                match record_val {
                    Value::Missing(numbers) => Ok(Value::Missing(numbers)),
                    Value::Record(fields) => {
                        fields.get(field_name).cloned().ok_or_else(|| RuntimeError {
                            message: format!("Record has no field: {}", field_name),
                        })
                    }
                    _ => Err(RuntimeError {
                        message: "Cannot access field of non-record value".to_string(),
                    }),
                }
            }

            Expr::RecordLiteral(_type_name, fields) => {
                let mut field_map = std::collections::HashMap::new();

                for (field_name, field_expr) in fields {
                    let field_value = self.eval_expr(field_expr)?;
                    field_map.insert(field_name.clone(), field_value);
                }

                Ok(Value::Record(field_map))
            }

            Expr::Lambda(lambda) => {
                // Capture current environment
                let bindings = self.environment.borrow().bindings.clone();
                let env = Arc::new(Mutex::new(CapturedEnv::from_map(bindings)));

                Ok(Value::Function(Closure {
                    params: lambda.params.clone(),
                    body: lambda.body.clone(),
                    env,
                }))
            }

            Expr::UnitMeasurement(value, unit) => {
                // For now, just evaluate the value and ignore the unit
                // TODO: Implement proper unit tracking
                let val = self.eval_expr(value)?;
                match val {
                    Value::Int(_) | Value::Float(_) | Value::Missing(_) => Ok(val),
                    _ => Err(RuntimeError {
                        message: format!("Cannot apply unit '{}' to non-numeric value", unit),
                    }),
                }
            }

            Expr::GratitudeLiteral(name) => {
                // Return a string for now
                // TODO: Implement proper gratitude tracking
                Ok(Value::String(format!("Thanks to {}", name)))
            }
        }
    }

    /// Execute a closure
    fn execute_closure(
        &mut self,
        closure: &Closure,
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        self.enter_call("This function")?;
        let result = self.execute_closure_body(closure, args);
        self.leave_call();
        result
    }

    fn execute_closure_body(
        &mut self,
        closure: &Closure,
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        if closure.params.len() != args.len() {
            return Err(RuntimeError {
                message: format!(
                    "Closure expects {} arguments, got {}",
                    closure.params.len(),
                    args.len()
                ),
            });
        }

        // Create new environment with captured environment as parent
        let captured_bindings = closure.env.lock().unwrap().bindings.clone();
        let new_env = Rc::new(RefCell::new(Environment::new()));

        // Add captured bindings
        for (name, value) in captured_bindings {
            new_env.borrow_mut().define(name, value);
        }

        // Bind parameters
        for (param, arg) in closure.params.iter().zip(args.iter()) {
            new_env.borrow_mut().define(param.name.clone(), arg.clone());
        }

        let old_env = std::mem::replace(&mut self.environment, new_env);

        // Execute closure body
        let result = match &closure.body {
            LambdaBody::Expr(expr) => self.eval_expr(expr),
            LambdaBody::Block(stmts) => {
                let mut res = Value::Unit;
                for stmt in stmts {
                    res = self.execute_statement(stmt)?;
                    if !matches!(self.control_flow, ControlFlow::None) {
                        break;
                    }
                }
                Ok(res)
            }
        };

        // Restore environment
        self.environment = old_env;

        result
    }

    /// Evaluate a literal
    fn eval_literal(&self, lit: &Literal) -> Value {
        match lit {
            Literal::Integer(n) => Value::Int(*n),
            Literal::Float(f) => Value::Float(*f),
            Literal::String(s) => Value::String(s.clone()),
            Literal::Bool(b) => Value::Bool(*b),
            Literal::Unit => Value::Unit,
        }
    }

    /// Evaluate binary operation
    fn eval_binary_op(
        &self,
        op: BinaryOp,
        left: Value,
        right: Value,
    ) -> Result<Value, RuntimeError> {
        match (op, left, right) {
            // Arithmetic
            (BinaryOp::Add, Value::Int(a), Value::Int(b)) => Ok(Value::Int(a + b)),
            (BinaryOp::Add, Value::Float(a), Value::Float(b)) => Ok(Value::Float(a + b)),
            (BinaryOp::Add, Value::Int(a), Value::Float(b)) => Ok(Value::Float(a as f64 + b)),
            (BinaryOp::Add, Value::Float(a), Value::Int(b)) => Ok(Value::Float(a + b as f64)),
            (BinaryOp::Add, Value::String(a), Value::String(b)) => Ok(Value::String(a + &b)),

            (BinaryOp::Sub, Value::Int(a), Value::Int(b)) => Ok(Value::Int(a - b)),
            (BinaryOp::Sub, Value::Float(a), Value::Float(b)) => Ok(Value::Float(a - b)),
            (BinaryOp::Sub, Value::Int(a), Value::Float(b)) => Ok(Value::Float(a as f64 - b)),
            (BinaryOp::Sub, Value::Float(a), Value::Int(b)) => Ok(Value::Float(a - b as f64)),

            (BinaryOp::Mul, Value::Int(a), Value::Int(b)) => Ok(Value::Int(a * b)),
            (BinaryOp::Mul, Value::Float(a), Value::Float(b)) => Ok(Value::Float(a * b)),
            (BinaryOp::Mul, Value::Int(a), Value::Float(b)) => Ok(Value::Float(a as f64 * b)),
            (BinaryOp::Mul, Value::Float(a), Value::Int(b)) => Ok(Value::Float(a * b as f64)),

            (BinaryOp::Div, Value::Int(a), Value::Int(b)) => {
                if b == 0 {
                    Err(RuntimeError {
                        message: "Division by zero".to_string(),
                    })
                } else {
                    Ok(Value::Int(a / b))
                }
            }
            (BinaryOp::Div, Value::Float(a), Value::Float(b)) => Ok(Value::Float(a / b)),
            (BinaryOp::Div, Value::Int(a), Value::Float(b)) => Ok(Value::Float(a as f64 / b)),
            (BinaryOp::Div, Value::Float(a), Value::Int(b)) => Ok(Value::Float(a / b as f64)),

            (BinaryOp::Mod, Value::Int(a), Value::Int(b)) => {
                if b == 0 {
                    Err(RuntimeError {
                        message: "Modulo by zero".to_string(),
                    })
                } else {
                    Ok(Value::Int(a % b))
                }
            }

            // Comparison
            (BinaryOp::Eq, a, b) => Ok(Value::Bool(a == b)),
            (BinaryOp::NotEq, a, b) => Ok(Value::Bool(a != b)),

            (BinaryOp::Lt, Value::Int(a), Value::Int(b)) => Ok(Value::Bool(a < b)),
            (BinaryOp::Lt, Value::Float(a), Value::Float(b)) => Ok(Value::Bool(a < b)),
            (BinaryOp::Lt, Value::Int(a), Value::Float(b)) => Ok(Value::Bool((a as f64) < b)),
            (BinaryOp::Lt, Value::Float(a), Value::Int(b)) => Ok(Value::Bool(a < (b as f64))),

            (BinaryOp::LtEq, Value::Int(a), Value::Int(b)) => Ok(Value::Bool(a <= b)),
            (BinaryOp::LtEq, Value::Float(a), Value::Float(b)) => Ok(Value::Bool(a <= b)),
            (BinaryOp::LtEq, Value::Int(a), Value::Float(b)) => Ok(Value::Bool((a as f64) <= b)),
            (BinaryOp::LtEq, Value::Float(a), Value::Int(b)) => Ok(Value::Bool(a <= (b as f64))),

            (BinaryOp::Gt, Value::Int(a), Value::Int(b)) => Ok(Value::Bool(a > b)),
            (BinaryOp::Gt, Value::Float(a), Value::Float(b)) => Ok(Value::Bool(a > b)),
            (BinaryOp::Gt, Value::Int(a), Value::Float(b)) => Ok(Value::Bool((a as f64) > b)),
            (BinaryOp::Gt, Value::Float(a), Value::Int(b)) => Ok(Value::Bool(a > (b as f64))),

            (BinaryOp::GtEq, Value::Int(a), Value::Int(b)) => Ok(Value::Bool(a >= b)),
            (BinaryOp::GtEq, Value::Float(a), Value::Float(b)) => Ok(Value::Bool(a >= b)),
            (BinaryOp::GtEq, Value::Int(a), Value::Float(b)) => Ok(Value::Bool((a as f64) >= b)),
            (BinaryOp::GtEq, Value::Float(a), Value::Int(b)) => Ok(Value::Bool(a >= (b as f64))),

            // Logical
            (BinaryOp::And, a, b) => Ok(Value::Bool(a.is_truthy() && b.is_truthy())),
            (BinaryOp::Or, a, b) => Ok(Value::Bool(a.is_truthy() || b.is_truthy())),

            (op, left, right) => Err(RuntimeError {
                message: format!("Cannot apply {:?} to {:?} and {:?}", op, left, right),
            }),
        }
    }

    /// Evaluate unary operation
    fn eval_unary_op(&self, op: UnaryOp, operand: Value) -> Result<Value, RuntimeError> {
        match (op, operand) {
            (UnaryOp::Neg, Value::Int(n)) => Ok(Value::Int(-n)),
            (UnaryOp::Neg, Value::Float(f)) => Ok(Value::Float(-f)),
            (UnaryOp::Not, val) => Ok(Value::Bool(!val.is_truthy())),
            (op, val) => Err(RuntimeError {
                message: format!("Cannot apply {:?} to {:?}", op, val),
            }),
        }
    }

    /// Check if a pattern matches a value
    fn pattern_matches(&mut self, pattern: &Pattern, value: &Value) -> Result<bool, RuntimeError> {
        match pattern {
            Pattern::Literal(lit) => {
                let lit_val = self.eval_literal(lit);
                Ok(lit_val == *value)
            }
            Pattern::Identifier(_name) => {
                // Identifiers always match and bind
                // TODO: Bind the value to the identifier
                Ok(true)
            }
            Pattern::Wildcard => Ok(true),
            Pattern::Constructor(name, inner_pattern) => match (name.as_str(), value) {
                ("Okay", Value::Okay(inner)) => {
                    if let Some(pat) = inner_pattern {
                        self.pattern_matches(pat, inner)
                    } else {
                        Ok(true)
                    }
                }
                ("Oops", Value::Oops(_)) => Ok(true),
                _ => Ok(false),
            },
        }
    }

    fn parse_capability(&self, permission: &str) -> crate::security::Capability {
        use crate::security::Capability;
        use std::path::PathBuf;

        let parts: Vec<&str> = permission.split(':').collect();
        let action_part = parts[0];
        let target = parts.get(1).map(|s| s.to_string());

        let action_parts: Vec<&str> = action_part.split('.').collect();

        match action_parts.as_slice() {
            ["file", "read"] => Capability::FileRead(target.map(PathBuf::from)),
            ["file", "write"] => Capability::FileWrite(target.map(PathBuf::from)),
            ["network", "connect"] | ["network", "http"] => Capability::Network(target),
            ["exec" | "execute", _] => Capability::Execute(target),
            ["env" | "environment", _] => Capability::Environment(target),
            ["process"] => Capability::Process,
            ["system"] | ["system", "info"] => Capability::SystemInfo,
            ["crypto"] => Capability::Crypto,
            ["clipboard"] => Capability::Clipboard,
            ["notify"] => Capability::Notify,
            _ => Capability::Custom(permission.to_string()),
        }
    }

    fn value_to_string(&self, value: &Value) -> String {
        match value {
            Value::Int(n) => n.to_string(),
            Value::Float(f) => f.to_string(),
            Value::String(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            Value::Unit => "()".to_string(),
            Value::Array(arr) => {
                let items: Vec<String> = arr.iter().map(|v| self.value_to_string(v)).collect();
                format!("[{}]", items.join(", "))
            }
            Value::Record(map) => {
                let items: Vec<String> = map
                    .iter()
                    .map(|(k, v)| format!("{}: {}", k, self.value_to_string(v)))
                    .collect();
                format!("{{{}}}", items.join(", "))
            }
            Value::Function(_) => "<function>".to_string(),
            Value::Okay(inner) => format!("Okay({})", self.value_to_string(inner)),
            Value::Oops(msg) => format!("Oops({})", msg),
            Value::Channel(_) => "<channel>".to_string(),
            Value::VmClosure { .. } => "<vm-closure>".to_string(),
            Value::Missing(_) => value.to_string(),
        }
    }
}

/// Whether whole-number arithmetic would not fit. An ordinary build panics or
/// wraps round here; an anything-goes run must do neither.
fn too_big(op: BinaryOp, left: &Value, right: &Value) -> bool {
    let (Value::Int(a), Value::Int(b)) = (left, right) else {
        return false;
    };
    match op {
        BinaryOp::Add => a.checked_add(*b).is_none(),
        BinaryOp::Sub => a.checked_sub(*b).is_none(),
        BinaryOp::Mul => a.checked_mul(*b).is_none(),
        BinaryOp::Div | BinaryOp::Mod => *a == i64::MIN && *b == -1,
        _ => false,
    }
}

/// Whether this library function reads or changes a channel.
fn uses_channel(name: &str) -> bool {
    let rest = name
        .strip_prefix("std.chan.")
        .or_else(|| name.strip_prefix("chan"));
    match rest {
        Some(rest) => matches!(
            rest.to_lowercase().as_str(),
            "send" | "recv" | "tryrecv" | "recvtimeout" | "close" | "isclosed" | "len" | "select"
        ),
        None => false,
    }
}

/// What a run of statements could change, worked out without running them.
#[derive(Default)]
struct Effects {
    declares: HashSet<String>,
    assigns: HashSet<String>,
    returns: bool,
    leaves_loop: bool,
    complains: bool,
    channels: bool,
    seen: HashSet<String>,
    /// Inside a function they call: its own names, which hide the caller's.
    hidden: HashSet<String>,
}

impl Effects {
    /// `own` is true for the statements themselves, and false inside a function
    /// they call: that function's declarations and returns are its own, but an
    /// assignment in it can reach a caller's variable.
    fn of_statements(
        &mut self,
        statements: &[Statement],
        functions: &HashMap<String, FunctionDef>,
        own: bool,
    ) {
        let outside = self.hidden.clone();
        for statement in statements {
            self.of_statement(statement, functions, own);
        }
        self.hidden = outside;
    }

    fn of_loop(&mut self, body: &[Statement], functions: &HashMap<String, FunctionDef>, own: bool) {
        // `stop` inside a nested loop leaves only that loop.
        let before = self.leaves_loop;
        self.of_statements(body, functions, own);
        self.leaves_loop = before;
    }

    fn of_statement(
        &mut self,
        statement: &Statement,
        functions: &HashMap<String, FunctionDef>,
        own: bool,
    ) {
        match statement {
            Statement::VarDecl(v) => {
                self.of_expr(&v.value, functions);
                if own {
                    self.declares.insert(v.name.clone());
                } else {
                    self.hidden.insert(v.name.clone());
                }
            }
            Statement::Assignment(a) => {
                if !self.hidden.contains(&a.target) {
                    self.assigns.insert(a.target.clone());
                }
                self.of_expr(&a.value, functions);
            }
            Statement::Return(r) => {
                self.returns |= own;
                self.of_expr(&r.value, functions);
            }
            Statement::Conditional(c) => {
                self.of_expr(&c.condition, functions);
                self.of_statements(&c.then_branch, functions, own);
                self.of_statements(c.else_branch.as_deref().unwrap_or(&[]), functions, own);
            }
            Statement::Loop(l) => {
                self.of_expr(&l.count, functions);
                self.of_loop(&l.body, functions, own);
            }
            Statement::While(w) => {
                self.of_expr(&w.condition, functions);
                self.of_loop(&w.body, functions, own);
            }
            Statement::AttemptBlock(a) => {
                // It catches its own complaints.
                let before = self.complains;
                self.of_statements(&a.body, functions, own);
                self.complains = before;
            }
            Statement::ConsentBlock(c) => self.of_statements(&c.body, functions, own),
            Statement::Expression(e) => self.of_expr(e, functions),
            Statement::SendMessage(s) => self.of_expr(&s.message, functions),
            Statement::EmoteAnnotated(e) => self.of_statement(&e.statement, functions, own),
            Statement::Decide(d) => {
                self.of_expr(&d.scrutinee, functions);
                for arm in &d.arms {
                    self.of_statements(&arm.body, functions, own);
                }
            }
            Statement::Break(_) | Statement::Continue(_) => self.leaves_loop |= own,
            Statement::WorkerSpawn(_)
            | Statement::ReceiveMessage(_)
            | Statement::AwaitWorker(_)
            | Statement::CancelWorker(_) => {}
            Statement::Complain(_) => self.complains = true,
        }
    }

    fn of_expr(&mut self, expr: &Spanned<Expr>, functions: &HashMap<String, FunctionDef>) {
        match &expr.node {
            Expr::Call(name, args) => {
                for arg in args {
                    self.of_expr(arg, functions);
                }
                self.channels |= uses_channel(name);
                if self.seen.insert(name.clone()) {
                    if let Some(function) = functions.get(name) {
                        // Only its own names count, not those of a function
                        // that called it, because it is looked at once.
                        let names = function.params.iter().map(|p| p.name.clone());
                        let outside = std::mem::replace(&mut self.hidden, names.collect());
                        self.of_statements(&function.body, functions, false);
                        self.hidden = outside;
                    }
                }
            }
            Expr::CallExpr(callee, args) => {
                // Which function this is cannot be told, so it might use one.
                self.channels = true;
                self.of_expr(callee, functions);
                for arg in args {
                    self.of_expr(arg, functions);
                }
            }
            Expr::Binary(_, a, b) | Expr::Index(a, b) => {
                self.of_expr(a, functions);
                self.of_expr(b, functions);
            }
            Expr::Unary(_, a)
            | Expr::UnitMeasurement(a, _)
            | Expr::Okay(a)
            | Expr::Oops(a)
            | Expr::Unwrap(a)
            | Expr::FieldAccess(a, _) => self.of_expr(a, functions),
            Expr::Array(items) => {
                for item in items {
                    self.of_expr(item, functions);
                }
            }
            Expr::RecordLiteral(_, fields) => {
                for (_, value) in fields {
                    self.of_expr(value, functions);
                }
            }
            // A closure works on copies of the variables it captured.
            Expr::Lambda(_)
            | Expr::Literal(_)
            | Expr::Identifier(_)
            | Expr::GratitudeLiteral(_) => {}
        }
    }
}

impl Default for Interpreter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_interpreter_new() {
        let interp = Interpreter::new();
        assert_eq!(interp.functions.len(), 0);
    }

    #[test]
    fn test_care_notice_for_skipped_consent() {
        let source = r#"
            #care on;
            to main() {
                remember x = 1;
                only if okay "file.read" {
                    x = 99;
                }
                give back x;
            }
        "#;
        let lexer = crate::lexer::Lexer::new(source);
        let tokens = lexer.tokenize().unwrap();
        let mut parser = crate::parser::Parser::new(tokens, source);
        let program = parser.parse().unwrap();
        let mut interp = Interpreter::new();
        assert_eq!(interp.run(&program).unwrap(), Value::Int(1));
        assert_eq!(interp.care_notices().len(), 1);
        assert!(interp.care_notices()[0].message.contains("Care note"));
        assert!(interp.care_notices()[0].message.contains("file.read"));
    }

    #[test]
    fn anything_goes_refuses_the_library_without_asking() {
        let file = std::env::temp_dir().join(format!("woke-refused-{}", std::process::id()));
        let text = |s: &str| Spanned::new(Expr::Literal(Literal::String(s.to_string())), 0..0);
        let write = |path: &str, what: Spanned<Expr>| {
            Spanned::new(
                Expr::Call("std.io.writeFile".to_string(), vec![text(path), what]),
                0..1,
            )
        };
        let path = file.to_str().unwrap();

        let mut interp = Interpreter::anything_goes(Problems::default());
        let refused = interp.eval_expr(&write(path, text("x"))).unwrap();
        assert!(matches!(refused, Value::Missing(_)));
        assert!(!file.exists());

        // Control: the same call does write once it is allowed.
        let allowed = crate::security::Capability::FileWrite(None);
        interp.capabilities.grant("*", allowed, "test");
        interp.eval_expr(&write(path, text("x"))).unwrap();
        assert!(file.exists());
        std::fs::remove_file(&file).unwrap();

        // Even when allowed, a missing value is never handed to the library.
        let gap = Spanned::new(Expr::Identifier("?1".to_string()), 0..0);
        interp.eval_expr(&write(path, gap)).unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn test_environment() {
        let mut env = Environment::new();
        env.define("x".to_string(), Value::Int(42));
        assert_eq!(env.get("x"), Some(Value::Int(42)));
    }

    #[test]
    fn test_eval_literal() {
        let mut interp = Interpreter::new();

        let int_lit = Spanned {
            node: Expr::Literal(Literal::Integer(42)),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&int_lit).unwrap(), Value::Int(42));

        let bool_lit = Spanned {
            node: Expr::Literal(Literal::Bool(true)),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&bool_lit).unwrap(), Value::Bool(true));

        let str_lit = Spanned {
            node: Expr::Literal(Literal::String("hello".to_string())),
            span: Span::default(),
        };
        assert_eq!(
            interp.eval_expr(&str_lit).unwrap(),
            Value::String("hello".to_string())
        );
    }

    #[test]
    fn test_eval_binary_arithmetic() {
        let mut interp = Interpreter::new();

        let left = Box::new(Spanned {
            node: Expr::Literal(Literal::Integer(10)),
            span: Span::default(),
        });
        let right = Box::new(Spanned {
            node: Expr::Literal(Literal::Integer(5)),
            span: Span::default(),
        });

        let add = Spanned {
            node: Expr::Binary(BinaryOp::Add, left.clone(), right.clone()),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&add).unwrap(), Value::Int(15));

        let sub = Spanned {
            node: Expr::Binary(BinaryOp::Sub, left.clone(), right.clone()),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&sub).unwrap(), Value::Int(5));

        let mul = Spanned {
            node: Expr::Binary(BinaryOp::Mul, left.clone(), right.clone()),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&mul).unwrap(), Value::Int(50));

        let div = Spanned {
            node: Expr::Binary(BinaryOp::Div, left, right),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&div).unwrap(), Value::Int(2));
    }

    #[test]
    fn test_eval_binary_comparison() {
        let mut interp = Interpreter::new();

        let left = Box::new(Spanned {
            node: Expr::Literal(Literal::Integer(10)),
            span: Span::default(),
        });
        let right = Box::new(Spanned {
            node: Expr::Literal(Literal::Integer(5)),
            span: Span::default(),
        });

        let lt = Spanned {
            node: Expr::Binary(BinaryOp::Lt, left.clone(), right.clone()),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&lt).unwrap(), Value::Bool(false));

        let gt = Spanned {
            node: Expr::Binary(BinaryOp::Gt, left.clone(), right.clone()),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&gt).unwrap(), Value::Bool(true));

        let eq = Spanned {
            node: Expr::Binary(BinaryOp::Eq, left, right),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&eq).unwrap(), Value::Bool(false));
    }

    #[test]
    fn test_eval_unary() {
        let mut interp = Interpreter::new();

        let val = Box::new(Spanned {
            node: Expr::Literal(Literal::Integer(42)),
            span: Span::default(),
        });
        let neg = Spanned {
            node: Expr::Unary(UnaryOp::Neg, val),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&neg).unwrap(), Value::Int(-42));

        let bool_val = Box::new(Spanned {
            node: Expr::Literal(Literal::Bool(true)),
            span: Span::default(),
        });
        let not = Spanned {
            node: Expr::Unary(UnaryOp::Not, bool_val),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&not).unwrap(), Value::Bool(false));
    }

    #[test]
    fn test_var_decl_and_access() {
        let mut interp = Interpreter::new();

        // remember x = 42;
        let var_decl = Statement::VarDecl(VarDecl {
            name: "x".to_string(),
            value: Spanned {
                node: Expr::Literal(Literal::Integer(42)),
                span: Span::default(),
            },
            unit: None,
            span: Span::default(),
        });

        interp.execute_statement(&var_decl).unwrap();

        // Access x
        let ident = Spanned {
            node: Expr::Identifier("x".to_string()),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&ident).unwrap(), Value::Int(42));
    }

    #[test]
    fn test_assignment() {
        let mut interp = Interpreter::new();

        // remember x = 10;
        interp
            .execute_statement(&Statement::VarDecl(VarDecl {
                name: "x".to_string(),
                value: Spanned {
                    node: Expr::Literal(Literal::Integer(10)),
                    span: Span::default(),
                },
                unit: None,
                span: Span::default(),
            }))
            .unwrap();

        // x = 20;
        interp
            .execute_statement(&Statement::Assignment(Assignment {
                target: "x".to_string(),
                value: Spanned {
                    node: Expr::Literal(Literal::Integer(20)),
                    span: Span::default(),
                },
                span: Span::default(),
            }))
            .unwrap();

        let ident = Spanned {
            node: Expr::Identifier("x".to_string()),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&ident).unwrap(), Value::Int(20));
    }

    #[test]
    fn test_conditional() {
        let mut interp = Interpreter::new();

        // when true { remember x = 1; }
        let conditional = Statement::Conditional(Conditional {
            condition: Spanned {
                node: Expr::Literal(Literal::Bool(true)),
                span: Span::default(),
            },
            then_branch: vec![Statement::VarDecl(VarDecl {
                name: "x".to_string(),
                value: Spanned {
                    node: Expr::Literal(Literal::Integer(1)),
                    span: Span::default(),
                },
                unit: None,
                span: Span::default(),
            })],
            else_branch: None,
            span: Span::default(),
        });

        interp.execute_statement(&conditional).unwrap();

        let ident = Spanned {
            node: Expr::Identifier("x".to_string()),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&ident).unwrap(), Value::Int(1));
    }

    #[test]
    fn test_loop() {
        let mut interp = Interpreter::new();

        // remember count = 0;
        interp
            .execute_statement(&Statement::VarDecl(VarDecl {
                name: "count".to_string(),
                value: Spanned {
                    node: Expr::Literal(Literal::Integer(0)),
                    span: Span::default(),
                },
                unit: None,
                span: Span::default(),
            }))
            .unwrap();

        // repeat 5 times { count = count + 1; }
        let loop_stmt = Statement::Loop(Loop {
            count: Spanned {
                node: Expr::Literal(Literal::Integer(5)),
                span: Span::default(),
            },
            body: vec![Statement::Assignment(Assignment {
                target: "count".to_string(),
                value: Spanned {
                    node: Expr::Binary(
                        BinaryOp::Add,
                        Box::new(Spanned {
                            node: Expr::Identifier("count".to_string()),
                            span: Span::default(),
                        }),
                        Box::new(Spanned {
                            node: Expr::Literal(Literal::Integer(1)),
                            span: Span::default(),
                        }),
                    ),
                    span: Span::default(),
                },
                span: Span::default(),
            })],
            span: Span::default(),
        });

        interp.execute_statement(&loop_stmt).unwrap();

        let ident = Spanned {
            node: Expr::Identifier("count".to_string()),
            span: Span::default(),
        };
        assert_eq!(interp.eval_expr(&ident).unwrap(), Value::Int(5));
    }

    #[test]
    fn test_array_literal_and_index() {
        let mut interp = Interpreter::new();

        // [1, 2, 3]
        let array = Spanned {
            node: Expr::Array(vec![
                Spanned {
                    node: Expr::Literal(Literal::Integer(1)),
                    span: Span::default(),
                },
                Spanned {
                    node: Expr::Literal(Literal::Integer(2)),
                    span: Span::default(),
                },
                Spanned {
                    node: Expr::Literal(Literal::Integer(3)),
                    span: Span::default(),
                },
            ]),
            span: Span::default(),
        };

        let arr_val = interp.eval_expr(&array).unwrap();
        assert!(matches!(arr_val, Value::Array(_)));

        // arr[1]
        let index = Spanned {
            node: Expr::Index(
                Box::new(array),
                Box::new(Spanned {
                    node: Expr::Literal(Literal::Integer(1)),
                    span: Span::default(),
                }),
            ),
            span: Span::default(),
        };

        assert_eq!(interp.eval_expr(&index).unwrap(), Value::Int(2));
    }

    #[test]
    fn test_result_types() {
        let mut interp = Interpreter::new();

        // Okay(42)
        let okay = Spanned {
            node: Expr::Okay(Box::new(Spanned {
                node: Expr::Literal(Literal::Integer(42)),
                span: Span::default(),
            })),
            span: Span::default(),
        };

        match interp.eval_expr(&okay).unwrap() {
            Value::Okay(v) => assert_eq!(*v, Value::Int(42)),
            other => panic!("Expected Okay, got {other:?}"),
        }

        // Oops("error")
        let oops = Spanned {
            node: Expr::Oops(Box::new(Spanned {
                node: Expr::Literal(Literal::String("error".to_string())),
                span: Span::default(),
            })),
            span: Span::default(),
        };

        match interp.eval_expr(&oops).unwrap() {
            Value::Oops(msg) => assert_eq!(msg, "error"),
            other => panic!("Expected Oops, got {other:?}"),
        }
    }

    #[test]
    fn test_string_concatenation() {
        let mut interp = Interpreter::new();

        let left = Box::new(Spanned {
            node: Expr::Literal(Literal::String("hello".to_string())),
            span: Span::default(),
        });
        let right = Box::new(Spanned {
            node: Expr::Literal(Literal::String(" world".to_string())),
            span: Span::default(),
        });

        let concat = Spanned {
            node: Expr::Binary(BinaryOp::Add, left, right),
            span: Span::default(),
        };

        assert_eq!(
            interp.eval_expr(&concat).unwrap(),
            Value::String("hello world".to_string())
        );
    }
}
