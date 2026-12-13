# Checking an agent's work: do the tests pass, and are they any good?

**Status: built for Python** (2026-12-12). Off by default. Tests written from the request, and other languages, are not built: see
[Build order](#build-order).

After an agent changes code, Wyrtloom runs the project's tests in a sandbox, measures how well they test *what
changed*, tells the agent what is missing, and records the result in the project's own documentation.

## Set up

Linux, with `bwrap`, `systemd-run` and `uv`. On the dashboard, as an Admin:

1. **Settings:** turn on *Check agents' work*, and set the agent's steps to 20
2. Restart Wyrtloom
3. **Projects:** press *Prepare checks* for each Python project

Or in `wyrtloom.toml`:

1. `[check] enabled = true`
2. `[security] allow_sandboxed_run = true`
3. `enabled = true` for the plugin `wyrtloom-check-python`
4. `[agent] max_steps = 20`, as an agent needs more steps to put right what a check finds

Then for each Python project: `wyrtloom prepare NAME`. Preparing is needed again when dependencies change. It installs pytest, coverage and what
the merged project names in `requirements*.txt` and `pyproject.toml`, under `check-data/`.

## Method

Nothing here is a method of our own. It joins four established ones:

1. **Goal, Question, Metric** (Basili and others, 1994) to choose the measures: start from the goal, ask the questions that
   tell whether it is met, and measure only what answers one of them.
2. **The RIPR model** (Ammann and Offutt, *Introduction to Software Testing*) for the questions. A test notices a fault only if
   it *reaches* it, the fault *infects* the state, this *propagates* to a result, and the test *reveals* it by checking that result.
3. **Mutation testing of changed code**, as Google does it in code review, to measure those.
4. **Tests from the requirement**, as in ISO/IEC/IEEE 29119-4, because the other three cannot tell whether the code does
   what was asked.

| Question | Measured by |
|---|---|
| 1. Does it work, and still work? | All tests, twice. Those that passed before must still pass |
| 2. Do tests **reach** the change? | Changed lines and branches that are run |
| 3. Would they **notice** a mistake in it? | Planted faults in the changed lines. One that is caught was infected, propagated and revealed |
| 4. Do they test **what was asked**? | Tests written from the request by a fresh model call, and tests that fail on the old code |
| 5. Was the check itself weakened? | Tests removed, skipped, or without any check; exclusions; changed test settings |

### What the research says

The main points. [checks-research.md](checks-research.md) has all sources, how far each was read, and the trials.

| Finding | Source | What follows |
|---|---|---|
| Among more than 24,000 developers, planted faults are shown only for changed lines, at most one per line and seven per file. Leaving out pointless ones raised the useful share from 15% to 89% | [Google 2021](https://arxiv.org/abs/2102.11378) | Do the same. Show faults one by one, not a score |
| Developers shown such faults write more and better tests, and the faults are linked to real high-priority bugs | [Google 2021](https://arxiv.org/abs/2103.07189) | Faults are good feedback for an agent |
| 73% of real faults are linked to common planted ones. 17% are linked to none, mostly wrong algorithms and missing code | [Just 2014](https://homes.cs.washington.edu/~mernst/pubs/mutation-effectiveness-fse2014.pdf) | Question 3 alone is not enough |
| No coverage figure is ideal. For a single change 90% is a good lower limit | [Google 2020](https://testing.googleblog.com/2020/08/code-coverage-best-practices.html) | 90% of changed lines |
| For tests written by a model, coverage and faults caught are useful signs if the code is right, and unreliable if it is wrong | [Zhao 2026](https://arxiv.org/abs/2607.22880) | Question 4 is needed most for agents |
| Of tests generated for real pull requests, 8–17% locked a bug in, and only 2–5% revealed one | [Charoosaei 2026](https://arxiv.org/abs/2610.11835) | The same |
| 80% of 86,156 test changes by coding agents had weak checks or none | [Banik 2026](https://arxiv.org/abs/2606.18168) | List tests that check nothing |
| Agents pass the tests they can see, and do less well on ones they cannot | [SpecBench 2026](https://arxiv.org/abs/2605.21384) | Do not let the agent be the only one to write tests |

The 2026 papers are recent preprints or new publications that others have hardly repeated yet.

## Trial

**Which measure tells a good test from a useless one?** One small change to a Python function, with six sets of
tests. All six pass.

| Tests | Changed lines run | New tests fail on the old code | Planted faults caught |
|---|---|---|---|
| Thorough | 3 of 3 | yes | 10 of 10 |
| An edge case missing | 3 of 3 | yes | 8 of 10 |
| Checks too loosely (`is not None`) | 3 of 3 | no | 3 of 10 |
| Checks nothing | 3 of 3 | no | 1 of 10 |
| Check that is always true | 3 of 3 | no | 1 of 10 |
| No new tests | 1 of 3 | no | 1 of 10 |

**Coverage alone is misleading:** tests that check nothing score full marks. What works is planting small faults in the
changed code, such as `>=` turned into `>`, and seeing whether a test fails (mutation testing).

**Can a model find a bug that is already in the code?** Four small Python functions with a deliberate bug. Solar Mini wrote tests
five times for each, in a fresh conversation:

| It was given | Found the bug | Sets with a wrong test |
|---|---|---|
| Only the code | 1 of 20 | 18 of 20, mostly demanding the bug |
| The request and the code | 20 of 20 | 1 of 20 |
| The request, but not the code | 20 of 20 | 8 of 20 |

**What matters is the request.** Hiding the code did not help and led to more wrong tests. The functions were tiny and the requests exact,
so real cards will do worse. This must be tried again on larger ones.

**What does it cost on real code?** Our own repos, in scratch copies:

| | Tool | Result | Time |
|---|---|---|---|
| Rust, 101 added lines in `wyrtloom-workspace-git` | `cargo-mutants` | 29 of 32 faults caught, 5 did not compile | 23 s, after an 8 s first build |
| TypeScript, all of `runStatus.ts` | Stryker | 87 of 96 caught | 5 s |
| TypeScript, whole dashboard | Vitest coverage | 46% of lines | 1 s |
| Python, 3 changed lines | `coverage.py`, and a small script for the faults | as above | 4 s |

Larger Rust crates build more slowly and will take longer. That, and coverage for Rust, which needs an
extra part of the toolchain (`llvm-tools`), have not been tried.

**Does a sandbox work here?** `bwrap` with `systemd-run` does, without root. Code in it could not reach the network, this
computer's own services or the home folder, and was held to its memory, processes, disk and time. The Rust runs above were
made in the same kind of sandbox, without the resource limits. The TypeScript runs were not sandboxed.

## Decisions

| Question | Choice | Why |
|---|---|---|
| One tool or one per language? | One shared check, and a small plugin per language | The tools differ, but the questions, the scores, the sandbox and the report should not |
| Measured against what? | Everything the card changed since it started, and the difference from its last check | An agent's every edit is a commit, so "since the last commit" would be one edit |
| What is judged? | The changed lines. Totals for the project are shown, not judged | An agent should not be blamed, or praised, for old code |
| Who judges? | Fixed rules, never a model. A model only writes extra tests, which then pass or fail, and warns about untested code | The result can be repeated and argued with. `SoftDevSpec.md` CG-4 asks for the same |
| Who writes the tests? | The agent, and a fresh model call that is given the request, the code, and not the agent's conversation | Someone who wrote a mistake tends to test for it too |
| One score? | No. A verdict and the numbers behind it | One number hides the reason and invites gaming |
| Does it decide about merging? | No, a person does, as now | Some faults make no difference, so no score is proof |
| Where is it recorded? | In a file in the project, written by the host when a card is merged | It stays with the code, and no agent can write it |

## What is measured

| Measure | Question it answers | Part of the verdict |
|---|---|---|
| Tests passed, failed and skipped | Does it work? | yes |
| Tests that passed before and now fail or are gone | Did it break or remove anything? | yes |
| Tests written from the request (*not built*) | Does it do what was asked? | yes, once someone has looked: see below |
| Tests without any check | Do they test at all? | shown, with a warning |
| Changed lines that tests run | Is anything not tested at all? | yes |
| Branches in them that no test takes | The same, more finely | shown; planted faults cover most of it |
| Planted faults caught in the changed lines | Would the tests notice a mistake? | yes |
| New tests that fail on the old code | Do they test this change? | shown; not possible in every language |
| Same result when run twice | Can the tests be relied on? | yes |
| Coverage of the project, and time taken, against before | Is it getting better or worse? | shown |
| Test settings changed, tests skipped or code excluded from measuring | Was the check itself weakened? | shown, with a warning |

Numbers of tests or lines of test code are not used: they are easy to raise without testing more.

| Verdict | When |
|---|---|
| **Good** | All tests pass twice, at least 90% of changed lines are run, and every planted fault is caught or explained |
| **Weak** | All tests pass, but something above is missed |
| **Failing** | A test fails, does not come out the same twice, or passed before and is gone or skipped |
| **Not checked** | No adapter, no tests, missing dependencies, no sandbox, or out of time. **Never shown as a pass** |

**Faults are not turned into a pass mark.** Some change nothing that a test could see, so a score of 100% cannot be asked for, and any lower
one would be arbitrary. Instead the agent either adds a test or says why the fault makes no difference. The reason is shown to the person who
merges. An explanation stays with its line when the line moves. At most one fault per line
and seven per file are shown, and none in lines such as logging.

**A failing test from the request is not proof** (*not built*)**.** In the trial up to 8 of 20 sets had a wrong one. So it is a disagreement: the agent fixes the
code, or says what is wrong with the test, and a person sees both. Tests that hold up join the project's tests.

## Flow

1. The agent can use one more tool at any step, `{"tool":"check"}`. It runs the tests and answers with failures, changed
   lines that no test runs, and faults that nobody noticed:

   > `src/shop.py:2`: no test fails if `total >= 100` becomes `total > 100`. Test a total of exactly 100.

   With `{"tool":"run","code":"…"}` it can run a short program in the same sandbox, to see what the code really does. It has 30 seconds, and
   nothing it changes is kept. The program is in the card's log.
   The agent answers a finding that needs no change with `{"tool":"explain","path":"…","line":9,"why":"…"}`.
2. When the agent says it is done, the host makes the full check itself, whether or not the agent did. *Not built:* first a fresh model
   call lists what the request asks for, point by point, and writes tests for it. The points are shown on the card.
3. **Failing** or **Weak** goes back to the agent with that list, at most twice. After that, or if
   it runs out of steps, the work goes to a person as it is, with the result of the check.
4. The card shows the verdict and numbers above the diff. Merging a card that is Failing or Not checked needs a second click
   that says so.
5. On merging, the host adds the record. If other work was merged since the check, the record says that both together
   were not checked. Checking again at that point would be better, and is not built.

A part of a split card has only its tests run. The whole is checked in full once its parts are together.

## Inspecting code that no test runs

Untested code is where something useless or harmful goes unseen. So when a check leaves changed code that no test runs, a **fresh model call**
looks at it. It is given the request, the files and those lines, but not the agent's conversation. It also gets changed files that
the checker cannot measure, such as shell scripts and build settings. For each piece it says what the code does, and then:

| Question | Answers | What happens |
|---|---|---|
| Is it needed for the request? | yes | The agent is told to test it |
| | no | The agent is told to remove it, or to say why it stays |
| | unclear | Shown to the person |
| Could it do harm? | none | Nothing |
| | possible | Shown to the person, with the reason |
| | clear, or possible in code that is not needed | Shown first on the card, and merging needs a second click |

- **It can only add warnings.** It never makes a verdict better, as it may be wrong or be fooled by the code it reads.
- The code is sent as labelled data, and the model is told that a comment calling code safe is a reason for suspicion.
- A piece without an answer is shown as *not inspected*, never as harmless.
- A model is not the only guard: calls that are often misused, such as `eval`, `subprocess` and `socket`, are listed by a fixed rule
  in **all** changed code, tested or not. Harmful code can have a test that runs it.
- No call is made if tests run everything. Otherwise it is one call per check, counted like any other.

In a trial on eight short cases Solar Mini flagged all harmful code and no harmless code:
[details](checks-research.md#can-a-model-judge-code-that-no-test-runs).

## The record

`docs/test-report.md` in the project, changed in the same commit as the merge. The newest result is shown in full and
each earlier one as a line in a table:

```markdown
# Test report

Written by Wyrtloom. Do not edit: changes are replaced at the next merge.

## Latest: free shipping from 100 — Weak

Card 3f2a…, commit 9bb0028…, 2026-12-12 18:10 UTC

**Why**

- no test notices a fault in 1 changed line

| | Result | Before |
|---|---|---|
| Tests | 14 passed, 0 failed, 0 skipped | 12 passed |
| Changed lines run | 3 of 3 | |
| Planted faults caught | 8 of 10 | |
| New tests that fail without the change | 2 of 2 | |
| Coverage of the project | 81% | 79% |

**Faults that no test noticed**

- src/shop.py, line 2: total \>= 100 → total \> 100

**Explained by the agent**

- src/shop.py, line 9: the list is already in order

Checked with: Python 3.11.15, pytest 9.2.0, coverage 7.18.0.
Merged by: autumn.

## All checks

| Date | Card | Verdict | Tests | Changed lines run | Faults caught | Coverage |
|---|---|---|---|---|---|---|

Stamp: 5c1e…
```

- **Only the host writes it**, under the lock that merges already take, so cards running together never conflict over it.
  An agent may not change it, even on a card that covers the whole project.
- **The stamp** is made by the core's `SecurityModule`, over the result and the commit it is about. At the next merge
  the host sees whether the files were edited since, and says so in the table. Only this installation can verify it, as the key
  (`check-data/stamp.key`) is secret.
- **The same result for programs** goes into `docs/test-report.json`, in the [in-toto test result](https://github.com/in-toto/attestation/blob/main/spec/predicates/test-result.md)
  format, an open one made for this. Other tools can then read it.
- The merge commit gets one line as well: `Wyrtloom-Check: weak; tests 14/14; changed lines run 3/3; faults caught 8/10`.
- Text from a model or a test is escaped, so that it cannot become a link, a picture or a heading.
- A file of your own with one of these names is left alone, and then there is no record.
- The name of whoever merged goes into the project's history. `report_names = false` leaves it out.

## One plugin per language

The core contract `wyrtloom.check` says what is asked and what is answered. Each language is a plugin in its own repository. The sandbox
is a part of `wyrtloom-check-python` that knows nothing about Python, and becomes a library when a second language needs it.

| | Python | Rust | TypeScript / JavaScript |
|---|---|---|---|
| Recognised by | any `.py` file | `Cargo.toml` | `package.json` |
| Tests | `pytest` | `cargo test` | `vitest`, later `jest` |
| Coverage | `coverage.py` | `cargo-llvm-cov` | `@vitest/coverage-v8` |
| Planted faults | our own, as they need only the tests that run each line | `cargo-mutants` | Stryker |
| New tests on old code | yes | only tests in files of their own, as unit tests sit in the code file | yes |

```rust
trait Checker {
    fn language(&self) -> &str;
    /// Whether it can check a project with these files.
    fn finds(&self, files: &[String]) -> bool;
    /// Whether it can measure this file.
    fn measures(&self, path: &str) -> bool;
    /// `stop` becomes true when a person stops the card.
    fn run(&self, job: &Job, stop: &dyn Fn() -> bool) -> Result<Measured, CheckError>;
    /// Run a program of the agent in a copy of the project, and return what it printed.
    fn try_out(&self, project: &str, at: &Path, program: &str, stop: &dyn Fn() -> bool) -> Result<String, CheckError>;
    /// Fetch what the project needs. The only step with a network, started by a person.
    fn prepare(&self, project: &str, at: &Path) -> Result<String, CheckError>;
}
```

- It returns measurements only. The core gives the verdict, the feedback and the record, so **Good** means the same everywhere.
- A project in several languages is checked by every plugin that fits, one after the other, each with its own copy. Together they have the time and the number of planted faults that one would have.
  The worst result counts. Coverage in percent is left out then, as the numbers of different tools do not add up. Changed files that none can measure are listed and inspected.
- If a language that the card changed could not be checked, the result is never a pass. If the card did not change it, there is a warning.
- The agent's tool `run` takes a `language` if there are several.
- A language without a plugin is **Not checked**. A measure that a language cannot take is left out and the report says so.

## Settings

```toml
[check]
enabled      = false   # it runs code from the project
max_minutes  = 10      # for a whole check
max_faults   = 100     # planted in one check; the report says how many more there could be
min_lines    = 90      # percent of changed lines that tests run
send_back    = 2       # times a check returns work to the agent
report_names = true    # whether the record names who merged
```

Only an Admin can change these, and they apply from the next start. Commands come from the plugin and never from the project or the agent.

## Security review

This is the first feature that **runs code an agent wrote**.

| Threat | Handling |
|---|---|
| It reads secrets or changes your files | The sandbox sees only a throwaway copy of the files in Git, the language's tools and fetched dependencies. No home folder, no keys, no environment variables |
| It sends data out | No network, not even to this computer. Test output does go to the LLM provider, as the project's files do now, and is cut to size |
| It uses up the machine | Memory, processes, disk and time are limited, and one check runs at a time |
| Installing dependencies runs code or fetches something harmful | Only a person installs them, from merged work, and only packages that are unpacked and not built. They run only in the sandbox. What a card adds is not there until then, and the check says so |
| It fakes a pass, for example by ending the test run early | A result counts only if it lists the tests, and a run that ends early is Failing. The tests run in the same process as what reports on them, so a determined fake is still possible. A person sees the diff |
| It makes the check easier instead of the code better | Removed and skipped tests, exclusions and changed test settings are listed. Lost tests are Failing |
| Harmful code that no test runs | Inspected by a fresh model call, and risky calls are listed by a fixed rule. Neither is proof |
| Test output tells the agent to do something else | Sent as labelled data, as for other tools |
| A sandbox that does not start looks like a failing test | This happened in the trial. The runner reports its own start, and without that the verdict is Not checked |
| A link in the copy leads the host elsewhere | The host reads results only as plain files of limited size, and follows no links |

It needs a new capability, `sandboxed_run`, separate from `allow_shell`. Without a working sandbox it refuses to run:
there is no unprotected mode. A sandbox shares the system's kernel, so a kernel flaw could get past it; a virtual
machine would be stronger, and slower.

## Limits

- **Good does not mean that the code is right.** Tests can confirm a mistake. Agents are told not to write such tests, but a small model still
  does at times: see [the trials](checks-research.md#can-the-agent-find-out-why-a-test-fails). Read what the tests expect.
- Only question 4 looks at whether the code does what you wanted, and it is the weakest: the same model may misread
  the request twice, and a vague request gives vague tests. Examples in the request help most.
- Linux only at first, as that is where `bwrap` works.
- Tests that need a network, a database or a screen cannot pass in the sandbox, so such projects are always Failing. Leaving
  tests out by name is not built.
- The project itself is not installed, only put on the path, also its `src` folder. Packages that must be built are refused.
- Code that tests run in a separate process counts as not run.
- Dependencies are the newest that fit, not those of a lock file.
- A harmful piece of code with a test that runs it is not inspected. Only the fixed list of risky calls names it.
- Several of our Rust repos keep `Cargo.lock` out of Git, so they could not be checked until that changes.

## Build order

1. **Python:** contract, sandbox, the `check` tool, coverage of changed lines, planted faults, inspection of untested code, the verdict on the card,
   and the record. **Built.**
2. **Tests from the request,** after a trial on larger tasks, which also settles whether the model should see the code.
3. **A button to check a project as it is now,** for your own commits.
4. **Rust and TypeScript,** one at a time.

Each stage is useful by itself, and is tried with a real model before the next one.
