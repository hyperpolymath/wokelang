// SPDX-License-Identifier: MPL-2.0
// Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
//! WokeLang Virtual Machine
//!
//! A bytecode compiler and stack-based VM for efficient execution.

pub mod bytecode;
pub mod compiler;
pub mod machine;
pub mod optimizer;

pub use bytecode::{CompiledFunction, CompiledProgram, OpCode};
pub use compiler::{BytecodeCompiler, CompileError};
pub use machine::{VMError, VirtualMachine};
pub use optimizer::Optimizer;

use crate::interpreter::Value;
use crate::lexer::Lexer;
use crate::parser::Parser;

/// Compile and run WokeLang source code using the VM
pub fn run_vm(source: &str) -> Result<Value, String> {
    run_vm_with_care_notices(source).map(|(value, _notices)| value)
}

/// Compile and run WokeLang source, also returning supportive `#care on`
/// notices (for example, why a consent block was safely skipped).
pub fn run_vm_with_care_notices(
    source: &str,
) -> Result<(Value, Vec<crate::care::CareNotice>), String> {
    // Lex
    let lexer = Lexer::new(source);
    let tokens = lexer
        .tokenize()
        .map_err(|e| format!("Lexer error: {}", e))?;

    // Parse
    let mut parser = Parser::new(tokens, source);
    let program = parser.parse().map_err(|e| format!("Parse error: {}", e))?;

    // Compile to bytecode
    let mut compiler = BytecodeCompiler::new();
    let mut compiled = compiler
        .compile(&program)
        .map_err(|e| format!("Compile error: {}", e))?;

    // Optimize
    let optimizer = Optimizer::new();
    optimizer.optimize(&mut compiled);

    // Execute
    let mut vm = VirtualMachine::new(compiled);
    let value = vm.run().map_err(|e| format!("VM error: {}", e))?;
    Ok((value, vm.take_care_notices()))
}

/// Compile WokeLang source to bytecode (without running)
pub fn compile(source: &str) -> Result<CompiledProgram, String> {
    let lexer = Lexer::new(source);
    let tokens = lexer
        .tokenize()
        .map_err(|e| format!("Lexer error: {}", e))?;

    let mut parser = Parser::new(tokens, source);
    let program = parser.parse().map_err(|e| format!("Parse error: {}", e))?;

    let mut compiler = BytecodeCompiler::new();
    let mut compiled = compiler
        .compile(&program)
        .map_err(|e| format!("Compile error: {}", e))?;

    let optimizer = Optimizer::new();
    optimizer.optimize(&mut compiled);

    Ok(compiled)
}

/// Disassemble bytecode for debugging
pub fn disassemble(program: &CompiledProgram) -> String {
    let mut output = String::new();

    for (func_idx, func) in program.functions.iter().enumerate() {
        output.push_str(&format!(
            "\n=== Function {}: {} (arity: {}, locals: {}) ===\n",
            func_idx, func.name, func.arity, func.locals
        ));

        // Constants
        if !func.constants.is_empty() {
            output.push_str("Constants:\n");
            for (i, c) in func.constants.iter().enumerate() {
                output.push_str(&format!("  {}: {:?}\n", i, c));
            }
        }

        // Instructions
        output.push_str("Code:\n");
        for (i, op) in func.code.iter().enumerate() {
            output.push_str(&format!("  {:04}: {:?}\n", i, op));
        }
    }

    if let Some(entry) = program.entry {
        output.push_str(&format!("\nEntry point: function {}\n", entry));
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_run_vm_simple() {
        let source = r#"
            to main() {
                give back 42;
            }
        "#;
        let result = run_vm(source).unwrap();
        assert_eq!(result, Value::Int(42));
    }

    #[test]
    fn test_run_vm_arithmetic() {
        let source = r#"
            to main() {
                remember x = 10;
                remember y = 20;
                give back x + y;
            }
        "#;
        let result = run_vm(source).unwrap();
        assert_eq!(result, Value::Int(30));
    }

    #[test]
    fn test_run_vm_function_call() {
        let source = r#"
            to double(n: Int) -> Int {
                give back n * 2;
            }

            to main() {
                give back double(21);
            }
        "#;
        let result = run_vm(source).unwrap();
        assert_eq!(result, Value::Int(42));
    }

    #[test]
    fn test_disassemble() {
        let source = r#"
            to main() {
                remember x = 5;
                give back x;
            }
        "#;
        let compiled = compile(source).unwrap();
        let disasm = disassemble(&compiled);

        assert!(disasm.contains("main"));
        assert!(disasm.contains("Code:"));
    }

    // --- Newly supported VM features ---

    #[test]
    fn test_vm_while_loop() {
        let source = r#"
            to main() {
                remember k = 0;
                while k < 5 {
                    k = k + 1;
                }
                give back k;
            }
        "#;
        assert_eq!(run_vm(source).unwrap(), Value::Int(5));
    }

    #[test]
    fn test_vm_while_break() {
        let source = r#"
            to main() {
                remember m = 0;
                while true {
                    m = m + 1;
                    when m == 3 {
                        break;
                    }
                }
                give back m;
            }
        "#;
        assert_eq!(run_vm(source).unwrap(), Value::Int(3));
    }

    #[test]
    fn test_vm_array_index() {
        let source = r#"
            to main() {
                remember xs = [10, 20, 30];
                give back xs[1];
            }
        "#;
        assert_eq!(run_vm(source).unwrap(), Value::Int(20));
    }

    #[test]
    fn test_vm_complain_raises_error() {
        let source = r#"
            to main() {
                complain "boom";
                give back 0;
            }
        "#;
        let err = run_vm(source).unwrap_err();
        assert!(
            err.contains("boom"),
            "expected error mentioning boom, got: {err}"
        );
    }

    #[test]
    fn test_vm_consent_denied_under_care() {
        // Under `#care on`, an ungranted consent block is skipped (deny-by-default),
        // so the assignment inside it does not run.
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
        assert_eq!(run_vm(source).unwrap(), Value::Int(1));
    }

    #[test]
    fn test_vm_care_notice_for_skipped_consent() {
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
        let (value, notices) = run_vm_with_care_notices(source).unwrap();
        assert_eq!(value, Value::Int(1));
        assert_eq!(notices.len(), 1);
        assert!(notices[0].message.contains("Care note"));
        assert!(notices[0].message.contains("Nothing in the block ran"));
    }

    #[test]
    fn test_vm_consent_runs_without_care() {
        // With `#care` off (the default), the consent block executes.
        let source = r#"
            to main() {
                remember x = 1;
                only if okay "file.read" {
                    x = 99;
                }
                give back x;
            }
        "#;
        assert_eq!(run_vm(source).unwrap(), Value::Int(99));
    }

    // --- Result constructors + built-ins from surface syntax ---

    #[test]
    fn test_vm_okay_oops_builtins() {
        assert_eq!(
            run_vm(r#"to main() { give back Okay(42); }"#).unwrap(),
            Value::Okay(Box::new(Value::Int(42)))
        );
        assert_eq!(
            run_vm(r#"to main() { give back Oops(99); }"#).unwrap(),
            Value::Oops("99".to_string())
        );
    }

    #[test]
    fn test_vm_result_builtins() {
        assert_eq!(
            run_vm(r#"to main() { give back isOkay(Okay(1)); }"#).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            run_vm(r#"to main() { give back isOops(Oops(1)); }"#).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            run_vm(r#"to main() { give back unwrap(Okay(5)); }"#).unwrap(),
            Value::Int(5)
        );
    }

    #[test]
    fn test_vm_len_and_tostring_builtins() {
        assert_eq!(
            run_vm(r#"to main() { give back len([1, 2, 3]); }"#).unwrap(),
            Value::Int(3)
        );
        assert_eq!(
            run_vm(r#"to main() { give back toString(42); }"#).unwrap(),
            Value::String("42".to_string())
        );
    }

    // --- Closures (immediately-invoked lambda via CallExpr) ---

    #[test]
    fn test_vm_immediately_invoked_lambda() {
        // (|x| x * 2)(21) -> 42 : MakeClosure + CallValue calling convention.
        let source = r#"
            to main() {
                give back (|x| x * 2)(21);
            }
        "#;
        assert_eq!(run_vm(source).unwrap(), Value::Int(42));
    }

    #[test]
    fn test_vm_lambda_two_args() {
        let source = r#"
            to main() {
                give back (|a, b| a + b)(15, 27);
            }
        "#;
        assert_eq!(run_vm(source).unwrap(), Value::Int(42));
    }

    #[test]
    fn test_vm_closure_captures_upvalue() {
        // The lambda captures the enclosing local `n` (= 10) by value.
        let source = r#"
            to main() {
                remember n = 10;
                give back (|x| x + n)(5);
            }
        "#;
        assert_eq!(run_vm(source).unwrap(), Value::Int(15));
    }

    #[test]
    fn test_vm_closure_captures_multiple() {
        let source = r#"
            to main() {
                remember a = 100;
                remember b = 20;
                give back (|x| x + a + b)(3);
            }
        "#;
        assert_eq!(run_vm(source).unwrap(), Value::Int(123));
    }
}
