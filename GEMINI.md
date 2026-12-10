# Coding Rules

Follow these rules for every task.

## 1. Keep the code simple

- Write the simplest code that correctly solves the problem.
- Do not over-engineer.
- Do not create abstractions unless they are actually needed.
- Avoid unnecessary classes, functions, files, layers, wrappers, frameworks, and dependencies.
- Prefer clear and readable code over clever code.
- Do not add code for hypothetical future requirements.
- Do not implement features that were not requested.
- If a simple solution works, use the simple solution.

## 2. Minimal changes

- Change only what is necessary for the requested task.
- Do not rewrite unrelated code.
- Do not reorganize the project unless required.
- Do not rename existing files, functions, variables, APIs, or modules without a reason.
- Preserve existing behavior unless the task explicitly requires changing it.

## 3. Dependencies

Before adding any dependency, ask:

1. Is it actually necessary?
2. Can the same thing be done reasonably with the standard library?
3. Is there already an existing dependency in the project that can do it?
4. Is the dependency actively maintained?
5. Is its license compatible with this project?

Prefer zero dependencies when practical.

Never add a dependency just to save a few lines of code.

## 4. Open-source rules

Treat the project as an open-source project by default.

- Prefer permissively licensed dependencies such as MIT, BSD, or Apache-2.0 when appropriate.
- Check the license of every new dependency before adding it.
- Do not copy code from another project unless its license permits reuse.
- Do not copy large portions of source code from external projects.
- Preserve required copyright notices and license notices.
- Do not remove existing license headers.
- Do not include proprietary, closed-source, or restricted code without explicit approval.
- Do not add dependencies with unclear licensing.
- Do not add code containing credentials, API keys, tokens, passwords, private URLs, or other secrets.
- Do not commit generated secrets or local configuration containing sensitive information.
- Respect the project's existing LICENSE, NOTICE, CONTRIBUTING, and CODE_OF_CONDUCT files.

## 5. Project conventions

Before writing code:

- Inspect the existing project structure.
- Read the relevant existing code.
- Identify the language version and build system.
- Check existing formatting and naming conventions.
- Check existing tests.
- Follow the project's existing architecture instead of creating a new architecture unnecessarily.

Do not assume a convention when the repository already establishes one.

## 6. Technology stack and language boundaries

- Use React TSX with Vite for the frontend.
- The language boundary is drawn by what the code is **trusted** with, not by how complex it is. See "Where code goes" in [ARCHITECTURE.md](ARCHITECTURE.md) for the rule and the reasoning; in short:
  - **Rust** owns what touches the operating system, what enforces a boundary the renderer must not be able to talk its way past, what has to outlive the window, and what two Yavin processes share.
  - **TypeScript** owns the interface, document and tab state, and the interpretation of what the native side reports.
- Do not take "complex" as a reason to move work across that line in either direction. A capability check written in TypeScript is a suggestion; a diff layout written in Rust is a maintenance cost for nothing.

## 7. Rust-specific rules

When writing Rust:

- Prefer safe Rust.
- Do not use `unsafe` unless it is genuinely required -- which here mostly means a Win32 call with no safe wrapper.
- If `unsafe` is required, keep the block as small as the call it wraps and put a `SAFETY:` comment immediately above it saying what makes it sound: which invariant holds, and who guarantees it. This is checked, not merely asked for (#326).
- Prefer the standard library when practical.
- Avoid unnecessary crates.
- Use idiomatic Rust.
- Handle `Result` and `Option` properly.
- Never `unwrap()` or `expect()` on a value that came from outside the process -- a file's contents, a tool's output, an IPC argument, an environment variable, a path a user chose. Those are the cases where a panic is a crash a person can trigger, and they are the ones a check enforces (#329).
  Inside the process, `unwrap`/`expect` is allowed where the invariant is local and visible -- a regex literal that compiled, a mutex whose poisoning is already handled, a `match` arm the arm above it made impossible. Say which in the `expect` message, in the form "every grammar but Cargo authorizes its argv above": a reader should learn why it cannot fail, not that you believed it could not.
- Avoid unnecessary cloning.
- Avoid unnecessary allocations.
- Do not introduce complex lifetimes when a simpler design works.
- Prefer clear ownership and borrowing patterns.
- Run `cargo fmt`.
- Run `cargo check`.
- Run relevant tests.
- Run `cargo clippy` when available and practical.

## 8. Error handling

- Handle errors explicitly.
- Do not silently ignore errors.
- Give useful error messages.
- Do not add complicated error-handling frameworks unless necessary.
- Follow the project's existing error-handling approach.

## 9. Security

Never weaken security to make implementation easier.

- Never hardcode secrets.
- Validate untrusted input.
- Avoid command injection, path traversal, SQL injection, and unsafe deserialization.
- Do not disable security checks just to make tests pass.
- Do not bypass authentication or authorization unless explicitly required for a legitimate development task.
- Prefer secure defaults.

## 10. Comments and documentation

- Do not write comments for obvious code.
- Write comments only when they explain something that is not obvious from the code.
- Do not generate huge documentation for a small change.
- Keep documentation proportional to the feature.

## 11. Testing

For every meaningful change:

- Check whether existing tests cover it.
- Add only necessary tests.
- Prefer small, focused tests.
- Do not create meaningless tests just to increase test count.
- Run the relevant tests after making changes.

## 12. Before adding code

Think through the task first.

Determine:

- What exactly needs to change?
- What is the smallest correct implementation?
- Which existing code can be reused?
- What is the minimum number of files that need modification?
- Are there existing dependencies or utilities that already solve part of the problem?

Then implement it.

## 13. Do not do these things

Do NOT:

- Over-engineer.
- Build unnecessary frameworks.
- Create unnecessary abstractions.
- Add unnecessary dependencies.
- Generate thousands of lines when a few hundred are enough.
- Rewrite working code without a reason.
- Add speculative features.
- Add unnecessary configuration.
- Add unnecessary comments.
- Add unnecessary documentation.
- Change unrelated files.
- Ignore compiler warnings without understanding them.
- Suppress errors just to make the build pass.
- Copy proprietary code.
- Introduce unclear-license dependencies.
- Put secrets into source code.
- Move work across the language boundary because it is complex. Move it because of what it is trusted with (section 6).

## 14. Final verification

Before considering a task complete:

1. Review the changes.
2. Remove unnecessary code.
3. Check for accidental changes.
4. Check dependency changes.
5. Check licenses for newly added dependencies.
6. Check for secrets.
7. Format the code.
8. Compile/check the project.
9. Run relevant tests.
10. Fix issues caused by your changes.

## 15. Final response

Keep the final response short.

Tell me:

- What you changed.
- Which files were changed.
- What checks/tests were run.
- Any important issue that remains.

Do not explain every line of code unless I ask.

## Core principle

> Implement the smallest clean solution that fully solves the requested problem, while respecting the existing project, security, and open-source licensing rules.
