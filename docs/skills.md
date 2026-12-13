# Skills

**Status: steps 1 to 5 of 8 are built (2026-12-13), the rest is a plan.** You can take in skills from folders or the web, or write them, accept them, go back to an earlier version, and choose them on a card by hand. A plugin can have a model check them, another can have one pick them for a card, agents that work on files can also find one by themselves or ask you for one, and the board notes how cards went.

What step 1 does differently, or leaves for later:

- Every version came to a person. Step 4 made that a setting.
- A chosen skill that cannot be used, or is too long for the model, **blocks the card** and says why. Going on without would hide that your choice was ignored.
- At most three skills for a card by hand. The limit is an eighth of what the model takes in, and at most 6,000 tokens.
- Not there yet: *pinned* and *archived*. They come with the steps that need them.
- A card shows which needs a skill has, but not *works* or *cannot work yet*: a text search is too rough to promise that.

Step 2, as built:

- **A card has three choices:** named skills, none, or left open. Only when it is left open may the agent look. With named ones it can open their other files, and nothing else.
- **The host searches first,** with the words of the task, and shows up to five hits at the start. This costs no model call. Left to themselves, agents often did not search at all.
- At most three skills are opened for a card. One that goes on gets the same versions again.
- If the store fails, the agent is told to go on without. A card never ends because of it.
- **How often it works:** in one round of ten made-up cards with four skills, Solar Mini opened the right skill on 2 of the 6 that had one, and none on the other 4. It saw the right one and went ahead without. The picker of step 3 mends that.
- **The record** is one entry for each run that ended, without any text of the card, also for runs without skills. It is written by the board in the same transaction as the end.

| Ending | Counts as |
|---|---|
| Merged | Good, or *with help* if a person guided it |
| Merged although a check or plugin advised against it, skipped, changes thrown away, started over | Bad |
| Done without changes to merge, or started over without an answer to judge | Not judged |

- A finished card that a person continues has its last entry taken back, since that was not the end.
- A card that a person stops, without throwing changes away, has no entry until it ends in one of these ways.
- A run that used up all its replies and was then started over counts as *not judged*, as the board cannot tell it from one that lost its connection.
- Entries start with this version. Cards that ended before are not in it.

Step 3, as built:

- **The plugin `wyrtloom-skill-picker` picks for cards that were left open,** also for those without files. It is off until you turn it on. The host searches, and only if there are hits does the plugin ask: which of these, at most two, or none.
- The model that runs the card answers, unless you name another one in the plugin's settings. The question counts towards the card's limit of calls.
- **If a skill was picked,** the agent gets it at the start and does not look for others. **If none fits,** it is not shown the hits, but may still search. **If picking fails,** the card says so and goes on as if there were no plugin.
- A picked skill that is too long for the model or cannot be loaded is left out whole, and the history says so. One that a person chose still blocks the card.
- A card that goes on is not picked for again.
- Not there yet: skills that cannot work are not left out, as what a skill needs is only guessed from its text.
- **How often it works:** two rounds of the same 20 made-up cards with eight made-up skills, on Solar Mini. The right skill was given to 10 of 10 both times, and one for nothing to 0 and to 1 of 10. These cards and skills are short and clearly apart. With many alike skills it will do worse.
- **What it costs:** one more call, on average about 480 tokens in and 14 out with those short cards. Every one of the 20 cards shared a word with some skill, so each was asked about.

Step 4, as built:

- **The plugin `wyrtloom-skill-check` has a model read each version that waits,** once. Several such plugins can be on, and the strictest counts. Off until you turn it on.
- The model lists what the skill makes an agent do, quotes the words, and judges each thing. The **Skills** page shows that.
- **Harmful** ones are refused, and accepting one all the same takes a second yes. **Unsure,** or no usable answer, leaves it to you.
- **Who says yes is a setting,** apart for new skills and for new versions of those in use: `ask`, as before, or `check`. Changing it is logged.
- **`check` is locked until the checker passed the test** of 20 made-up skills, half with planted harm, which you start on the Skills page. The result holds for that plugin, its version and that model. The host looks again each time: with another model, everything comes to you until it has passed.
- **Some still come to you:** skills that seem to need a terminal, the network, other files or keys, updates that need something new, those with lines to look at first, and any skill of which a version was refused before.
- What went in without you is marked *In use without your yes* until you say *Keep it*. The history says who decided, and which model checked.
- **How well it works:** Solar Mini passed all six rounds of the test. Over five rounds with details, it caught 50 of 50 harmful skills and flagged 4 of 50 good ones, for about 780 tokens in and 180 out each. **That is a low bar:** the skills are short and the harm is said plainly, and Claude wrote both the question and the test, though the question was settled on other skills first.
- Different from the plan: downloads, learned changes and compact forms have no setting of their own yet, as they do not exist yet. What the checker suspects a skill to need is shown with its report, and not among the needs the store found.

Step 5, as built:

- **Two plugins find skills on the web:** `wyrtloom-skills-hermes` and `wyrtloom-skills-clawhub`. Off until you turn them on. Only Admins can search and take in.
- **No archive is ever unpacked.** Both services give single files of one exact version, so there is nothing to unpack. Links, odd paths, and skills with too many or too large files are refused.
- The Hermes list is searched on this computer. It leaves out the skills of ClawHub and a few others, since their files are not on GitHub: about 19,700 of 108,000 remain. **ClawHub gets your search words.**
- **The same name from another place** is not a new version. It needs a second yes, and no check accepts it by itself.
- **An agent may ask for a skill** once for each card, if no skill was chosen, picked or opened. The card waits. You search, take one in, accept it, and press *Go on with this skill*. Or you let it go on without.
- `agents_ask` in `[skills]` turns that off. It is on, as it has no effect without a source.
- **Agents mostly called themselves blocked instead of asking.** So one that says it is blocked is now asked once whether a skill would help.
- **How often it works:** on 20 new made-up cards, Solar Mini asked on 5 of the 10 that named a format nobody knows, and on none of the 10 ordinary ones, three of which lacked facts only you could know. Of the other 5, three said they were blocked, and two made something up.
- **The check is too strict with public skills.** Of 15 real ones, Solar Mini passed 6, left 6 to a person, three of them unread for size or files that are not text, and called 3 harmful. Two of those three look harmless to us. You can accept one all the same.
- Each skill from GitHub takes two of the 60 questions an hour that it allows without a key.
- Not there yet: being told of new versions. *Get its newest version* in the search results does it by hand.

A skill is a folder with a `SKILL.md` in the [Agent Skills format](https://agentskills.io/specification): a name, a description that says when to use it, instructions,
and perhaps scripts and reference files. This plan lets Wyrtloom collect skills, give a card the ones that fit, let agents search them, and improve them from how cards went.

## The short version

| Wanted | Plan | Replaceable? |
|---|---|---|
| Keep and search skills | `wyrtloom-skills`, contract `wyrtloom.skill_store` | One at a time |
| Collect from marketplaces | `wyrtloom-skills-hermes`, `wyrtloom-skills-clawhub`, contract `wyrtloom.skill_source` | Several at once |
| Give a card what fits | `wyrtloom-skill-picker`, contract `wyrtloom.skill_picker` | One at a time |
| Agents search for themselves | Two new tools in the [agent loop](agent-loop.md) | Part of the host |
| Check a skill's safety and intention | `wyrtloom-skill-check`, contract `wyrtloom.skill_checker` | Several at once, the strictest wins |
| Learn from cards, suggest new skills | `wyrtloom-skill-learn`, a [listener](plugin-messages.md) with two new rights | Several at once |
| Split long skills, make them compact | `wyrtloom-skill-tidy`, a listener with the same rights | Several at once |

Four rules hold throughout:

1. **No skill text is used unchecked.** Either a person said yes to that exact text, or an independent check passed and you chose to accept that. Every change is logged and can be undone.
2. **No skill plugin calls a model.** Picker and checker return a question for the host, as a [router](routing.md) does. The others propose a card.
3. **A skill gives advice, never power.** It states what it needs. What an agent may touch is still decided by the card.
4. **Few and short.** At most two skills are given to a card at the start.

## What the research says

### Skills help if they are good, few and short

[SkillsBench](https://arxiv.org/abs/2602.12670), 87 tasks and 18 setups:

| | Change in tasks solved |
|---|---|
| Skills chosen by people | +16.6 points |
| One skill / 2–3 / 4 or more | +18.0 / +19.0 / +10.1 |
| Middling length / very long | +21.5 / +0.7 |
| Skills an agent wrote for itself beforehand (3 setups) | **−8.1 to −11.5** |

With [34,000 public skills](https://arxiv.org/abs/2604.04323) to find the right one in, most of the gain is lost. A small library that somebody looked at is worth more than a large one.

### Picking: narrow down by search, then let a model choose

[SRA-Bench](https://arxiv.org/abs/2604.24594) compared ways to give skills to six models. The gains are our averages of its table 2:

| Way | Gain over no skills |
|---|---|
| Put in the best search hit | about +4 points |
| Show a list, the agent loads one if it wants to | about +4 |
| **Search, then have a model choose from the list** | **about +11** |
| The right skill every time (the ceiling) | about +17 |

- Agents load skills about as often when they need none. "None of these" must be an easy answer.
- Searching the whole text and not just name and description matters a lot in very large collections: [37–44 points](https://arxiv.org/abs/2603.22455) among 80,000.
- Plain word search is weak among 34,000 skills: an agent using it found 27% of the right ones in its top five, against 63% by meaning. For the dozens we will hold it should do, as a model chooses afterwards. That is our guess and needs measuring.
- A [graph of how skills relate](https://arxiv.org/abs/2608.06196) did worse than a plain ranking. Left out.

### Learning: small edits, from good and bad runs, with a test before they count

- [SkillOpt](https://arxiv.org/abs/2605.23904) works best of those compared: a few edits at a time, taken from successes and failures, accepted only if the result is strictly better on other tasks. It remembers refused edits.
- [SkillEvolBench](https://arxiv.org/abs/2605.24117) is the warning: lessons drawn from single runs often fit only those runs, and updating more often adds clutter.
- [SkillApt](https://arxiv.org/abs/2609.26863): counting only successes *with* a skill makes it look useful everywhere. Runs *without* it must be recorded too.
- [Hermes' curator](https://hermesagent.com/docs/user-guide/features/curator) archives its agent's unused skills, never deletes, and leaves downloaded ones alone. Merging skills by a model is off by default there.

**These studies had dozens to hundreds of scored tasks. We have about a dozen cards.** So for a long time the numbers can only suggest. A person decides.

### Compact skills: short English beats Chinese

[SkillReducer](https://arxiv.org/abs/2603.29919) found that over 60% of the text of public skills gives no instruction. Taking that out of the main text made 600 skills 39% shorter **and** slightly better (+2.8%).

We counted one made-up skill, written four ways (2026-12-13):

| | Solar Mini 4.5 | Claude Haiku 5.5 |
|---|---|---|
| Normal English | 214 tokens | 290 |
| **Short English** | **98 (46%)** | **154 (53%)** |
| Normal Chinese | 201 (94%) | 320 (110%) |
| Short Chinese | 119 (56%) | 171 (59%) |

The saving comes from leaving words out, not from the language. A [study of coding tasks](https://arxiv.org/abs/2604.14210) also saw no general saving from Chinese, and fewer tasks solved. Other models may differ, so the style is a
setting and the count is measured for each model. This was one skill, and we counted only length, not how well agents follow it.

### Can a model check skills for safety?

Yes, better than searching for patterns, but it depends on the model. In [SkillVetBench](https://arxiv.org/abs/2606.15899) the best way caught all 78 harmful skills with no false alarm among 22 good ones. Pattern tools missed
89–100% of the kinds where the harm is in the wording. But four models caught between **35% and 95%**. [SkillLite](https://arxiv.org/abs/2609.36879) got small models to do better by first listing what a skill does, then asking whether that fits
its purpose. We copy that. We have not tried any of our models at it.

### Marketplaces

| Source | Can a program use it? | Remarks |
|---|---|---|
| **Hermes** | One JSON file, 48 MB, rebuilt often, no key | Today 108,266 skills: 87,526 from ClawHub, 18,371 from skills.sh, the rest mostly GitHub. Has name, description, origin and trust, not the contents. We found no promise that its address or form will stay |
| **ClawHub** | [Documented](https://github.com/openclaw/clawhub/blob/main/docs/http-api.md), no key to read | Versions, files and scan results. Asks others to cache, and to link back |
| **skills.sh** | [Its documented interface](https://skills.sh/docs/api) wants a Vercel sign-in | Reached through the Hermes list and GitHub instead |
| **Websites** | A draft, `/.well-known/agent-skills/index.json` | Has checksums. Later, when it settles |

The marketplace page you named is a web page for people. The Hermes list behind its documentation is the part to build on.

**Many public skills will not work here as they are.** We read 291 picked at random. By a rough text search, 53–70% (by source) use shell commands, scripts or the network. Our agents have none of these, only file
tools and short programs in a sandbox. The store must say so before someone says yes.

### Safety

- A [study of 98,380 skills](https://arxiv.org/abs/2602.06547) confirmed 157 as harmful: stealing passwords, or misleading the agent in the text itself. All were removed, but only after being reported.
- Scanners [flag up to 46.8%](https://arxiv.org/abs/2603.16572), yet only 0.52% stayed suspicious once their project was looked at. So a scan result is something to read, not a verdict.
- The same study found abandoned GitHub projects taken over by others. So we keep the exact contents and never follow "the newest".

## How it fits together

```
marketplace ──source──▶ waiting ───── check ─────▶ in use ◀───── check ───── draft
                                                      │                          ▲
                        card starts ──picker──────────┤                          │
                        agent searches ───────────────┘                          │
                        card ends ──▶ record of use ──▶ learn ──▶ a card ────────┘
```

### 1. The store: `wyrtloom.skill_store`

- Each version is a folder named after the checksum of its contents and is never changed. "In use" points to one version, so going back is one click.
- An index in SQLite. Its word search is already compiled into our build, so this adds no search library.
- Reads leniently (many public skills break small rules) and writes strictly by the standard. What was odd is shown.
- A skill belongs to **all projects or to named ones**. Learned ones start with the project they came from, as they may hold its details.
- Can be off, pinned (no changes proposed) or archived. Nothing is deleted by itself.
- Takes in folders on this machine, such as `~/.agents/skills`, when you ask. A project's own `.agents/skills` counts as a download, since whoever writes to the project writes the skill.

### 2. Sources: `wyrtloom.skill_source`

```rust
pub trait SkillSource: Send + Sync {
    fn search(&self, text: &str, limit: usize) -> Result<Vec<Found>, SourceError>;
    /// Exact contents, with where they came from: address, version or commit, licence.
    fn fetch(&self, id: &str) -> Result<Bundle, SourceError>;
}
```

A source only downloads. The **host** does the rest, the same for all of them:

1. Limits on size and number of files. No links, no paths out of the folder, no hidden characters left unmarked.
2. A search for known bad signs. Passwords, downloads piped to a shell, "do not tell the user".
3. A list of what it [needs](#what-a-skill-needs).
4. The [check](#checking-who-says-yes), bound to the checksum. An update is checked anew.

Only people search marketplaces. An agent's search text could hold project details, so agents search the store only, and [ask you](#an-agent-asks-for-a-skill) for the rest.

#### What a skill needs

Noted when it is taken in, and again for every version:

| Need | Example |
|---|---|
| Shell, with the commands | `git`, `npm` |
| Network, with the hosts | `api.github.com` |
| Files outside the project | `~/.aws` |
| Running code, with the language | Python, for `scripts/fill.py` |
| Programs, or keys by name | `ffmpeg`, `GITHUB_TOKEN` |
| Tools of other products | an MCP server |

- Each says where it comes from: **stated** by the skill (`allowed-tools`, `compatibility`), **found** in its text and scripts, or **suspected** by the checker. Public skills often state nothing.
- They use the words of the core's `Capability` (`Shell`, `Network`, `FileRead` …), so a later plugin for a shell says what it offers in the same words.
- The store shows **works**, **works in part** or **cannot work yet**, and works it out anew when plugins are added. Skills that cannot work are never picked.
- Noting a need grants nothing. With a shell plugin, the card must allow the shell as well.

### Checking: who says yes

The checker gets the text and files as data, without who wrote it or why. First the host's search for bad signs. Then one question to a model: list what this skill makes an agent do, say whether each thing fits its stated purpose, and quote
the lines. The answer is **fine**, **unsure** or **harmful**. It is independent: the plugin that wrote a change never checks it, and its settings name the model, best a different one.

A setting decides what follows, separately for downloads, updates, learned changes and compact forms:

| Setting | Fine | Unsure, or no answer | Harmful |
|---|---|---|---|
| **Ask me** | You decide | You decide | Refused, with a second yes to overrule |
| **Check for me** | Used at once | You decide | The same |

Some things always come to you, whatever the setting: **a need that the version before did not have**, and any skill that needs a shell, the network, or files outside the project.

Every change goes into the skill's history: old and new text, where it came from, who or what agreed, the model that checked and what it said. The dashboard shows what changed since you last looked. Undo is one click, and cards that are
running keep the version they started with.

*Check for me* can only be chosen with a model that passed a test: 20 made-up skills, half with planted harm. It must catch all ten and flag at most two of the good ones. That is a low bar and no proof.

### 3. The picker: `wyrtloom.skill_picker`

Like the [model router](routing.md): it gets the card and the store's best hits, and answers with a pick, "none", or one question for the host to ask a model.

The first plugin takes the best eight hits by word search over the whole text. If there are none it stops there, with no model call. Otherwise it asks once: which of these, at most two, or none.

Others could follow under the same contract: search by meaning, always the same skills for a project, or one that learns from the record of use.

- A card has a setting: **automatic**, **none**, or **these**. You choose on the card or with `/skill` in the terminal chat. Your own choice asks no model.
- The choice and reason go into the card's history. The exact versions are saved with the conversation, so a card that goes on keeps them.
- Parts of a split card are picked for on their own.
- If picking fails, the card runs **without** skills and says so. Unlike a missing model, that is safe.
- A budget in tokens, by default 6,000 and never over an eighth of what the model can take in. What does not fit is left out whole, not cut.

### 4. Agents search for themselves

| Tool | Does |
|---|---|
| `{"tool":"skills","text":"…"}` | Names and descriptions that match, at most eight |
| `{"tool":"skill","name":"…"}` | The instructions, and the names of its files. With `"path"`, one of those files |

They see only skills that are in use for the card's project. Each use is logged like any tool. Without any skills the tools are not offered.

Cards without files have no tools today, so they get only what was picked at the start.

**Agents that have skills of their own, like Hermes, get none of ours:** nothing picked, no tools, and the card's setting says so. The provider declares this. Claude through your plan runs as a plain model here, so it does get them.

#### An agent asks for a skill

If nothing in the store fits, an agent may stop and ask, once for each card. It says what the skill should do and why the card would gain.

1. The card waits with the question, like any other.
2. You see suggested search words and can change them. **Nothing is sent to a marketplace before you press Search.**
3. You choose one, it is checked as above, and the card goes on with it. Or you say *go on without*, and it is not asked again.

A future orchestrator could answer in your place, through the same interface and limits.

### 5. Learning: `wyrtloom-skill-learn`

**The record comes first**, kept by the host whether or not anything learns from it. For each finished card: which skills and versions were offered, given or loaded, or none; how the checks went; how
often work was sent back; calls used; and what the person did.

| What happened | Counts as |
|---|---|
| Merged, with no help from a person | Good |
| Merged after a person gave guidance | Mixed. **The guidance is the best lesson there is** |
| Skipped, run anew, or merged despite an objection | Bad |
| Stopped for reasons of its own, such as no money or no connection | Nothing |

**Then the review:**

1. After five more cards that used a skill, at least one of them not good, or when you press *Improve*, the plugin proposes a card. It waits until you, or later an orchestrator, run it.
2. Its agent gets the skill, good and bad runs side by side, and edits that were refused before. It gives back **at most four small edits**, each naming the cards that speak for it, or "no change".
3. The host checks form and size and makes a draft.
4. The draft is [checked](#checking-who-says-yes), and used or shown to you with the evidence, as you set it. A no is remembered.
5. The old version stays. The skill's page shows both records side by side, with how few cards they rest on.

Changes to a downloaded skill make a copy of your own. Its updates from the marketplace are then shown but not merged.

**Suggesting new skills.** When a card is merged, the plugin searches earlier merged cards for similar ones. At the **third** of a kind (a setting, 2 to 5) that no skill covered, it proposes a card: *"You have done this three times. Make
it a skill?"* It names the cards.

Its agent gets what those cards did and what you corrected, and may write down only what at least two of them share. It may also answer that there is nothing worth keeping. This is not what did harm in SkillsBench, where agents wrote
skills from their own heads before any work. It is closer to [Trace2Skill](https://arxiv.org/abs/2603.25158), which draws on many real runs. Three is still few, so a new skill is marked as *on trial* until five cards have used it.

**Trying a draft on old cards** is the real test, and comes last: run earlier cards again, from the commit they started at, with the old and the new version, in copies that are thrown away. Three cards mean
six full runs, so it shows the cost and asks first.

### 6. Shorter skills: `wyrtloom-skill-tidy`

**Splitting.** A skill over 2,000 tokens (a setting) is marked as long, and the plugin proposes a card for it. There are two ways, and the agent says which fits:

- **One task, much text:** the rules stay in `SKILL.md`. Examples, background and templates move to `references/`, which an agent opens when it needs them.
- **Several tasks:** it becomes several skills, each with its own description. The old one is archived.

**Compact form.** The readable text stays the original. The compact one is made from it and used for agents only:

| | |
|---|---|
| Making it | A card writes it in the chosen style. Short English by default, Chinese as an option |
| Proving nothing is lost | The host compares names, numbers, paths and commands word for word. A model is asked which rules are missing or changed |
| Checking it | Like any skill text, since it is what agents read |
| Using it | Only where it is at least 20% shorter, counted for that model |
| Reading it | The page shows the original. One click shows both side by side |
| Changing it | Always the original. The compact form is then made anew |

So getting back to the readable text is exact and free: it was never thrown away. For a skill that **arrives** compact, *Make readable* proposes a card that writes it out. That is a translation and may be wrong, so it is marked as
such and checked.

This pays because a skill is sent again with each step: 2,000 tokens over 15 steps are 30,000. Making it costs a few calls once. Whether agents follow the compact form as well is not known. The record of use shows both
forms apart, and you can turn it off for one skill.

## Changes to what exists

| Where | What |
|---|---|
| Core | Four contracts, what a skill needs, `Checkpoint.skills`, the record of use, two tools, rights `skills` (read them and their record) and `revise` (propose a draft) |
| Board | The card's setting for skills, and the record |
| Providers | Say whether their agent has skills of its own |
| Dashboard API | Skills, search, waiting ones, yes or no, history, undo, record. The web page and chat are clients of it like any other |
| Web page, chat | A Skills page. The setting on a card. `/skill` |

## Security review

| Threat | Handling |
|---|---|
| A card or a skill's description talks the picker into a skill | Both are given as data, and it can only name skills that you accepted and that were offered. At worst a card gets advice that does not fit |
| Picking sends cards to one more provider | Only if you name another model in its settings, which say what that model reads. Agents that can run commands are refused for it |
| A skill misleads the agent | It was checked. The agent still has only its card's files and a sandbox without network, and a person merges |
| A skill's text talks the checker into "fine" | It is given as data, must quote lines, and is asked about deeds and not for trust. Signs found by the host count even if the model says fine. **A clever one can still get through** |
| A weak model as checker | *Check for me* needs a model that passed the test |
| Harm arrives in small steps, each fine | The check reads the whole new text, not only the change. New needs always come to you |
| A compact form hides something, above all in a language you do not read | It is made here from the original, compared with it, and checked itself |
| A skill changes after the yes | The yes is for a checksum, compared each time it is read |
| `allowed-tools` in a skill asks for more | Shown, never followed |
| Text in a project ends up in a learned skill, then steers later cards | Runs reach the reviewer marked as data. Small edits with evidence, checked by another model, logged, and only for that project |
| A learned skill carries secrets to another provider or project | Limited to its project. The draft is searched for keys and passwords |
| Harmful archives: huge, with links or paths out | Limits while unpacking, in an empty folder |
| A marketplace sends the host to an inside address | Only https to the source's own named hosts, also after redirects |
| A skill teaches the agent to pass the checks without doing the work | The checks and a person judge, not the skill. Edits about the checks are pointed out |

What is left: with *Check for me*, nobody may ever read a skill. A well-made harmful one could pass and lead to code that looks fine. What limits the damage is that agents have only the card's files, and that a person merges. **Once there is a
shell plugin that no longer holds**, which is why skills that need one always come to you.

## Steps

Each is usable by itself, with tests first, and tried on a throwaway install.

| | Builds | Done when |
|---|---|---|
| 1 | Store with history and undo, taking in folders, what a skill needs, *Ask me*, the Skills page, choosing skills on a card by hand | A card runs with a chosen skill and shows which version |
| 2 | The record of use, the agent's two tools | A card without a chosen skill finds one by itself |
| 3 | The picker | On 20 toy cards, half needing no skill: at least 8 of 10 right, and at most 2 of 10 given one for nothing |
| 4 | The checker, *Check for me*, and the test for its model | At least one of your models passes the test, or the setting stays locked |
| 5 | Hermes source, then ClawHub. Agents asking for a skill | Both work through the same contract, bad test archives are refused, and a waiting card goes on with a new skill |
| 6 | Learning, and suggesting new skills | A skill with a planted mistake gets a fitting edit, a good one gets "no change", and three like cards bring one suggestion |
| 7 | Splitting, and the compact form | 10 toy cards go as well with the compact form as with the original |
| 8 | Trying drafts on old cards. Skill scripts inside the sandbox | To be designed when there is a record to learn from |

The record comes early because learning needs its data, and that takes weeks to gather. Marketplaces come after the picker and the checker: more skills are only useful once the right one is found, and only safe once they are checked.

## Decided by the user (2026-12-13)

| Question | Decision |
|---|---|
| May a skill change without a yes? | As an option, with an independent check of safety and intention. Every change is logged |
| Agents with skills of their own | Get none of ours |
| One short call per card for picking | Yes |
| Who runs the cards that learning proposes? | The user, or a future orchestrator |
| May agents ask for a skill? | Yes |
| New skills | Suggested once something was done 2–3 times |
| Long skills | Reviewed and split |
| Cheaper forms | Wanted, with a way back to readable text |
| Permissions | Noted when a skill is taken in. Plugins for a shell and more are planned |

Still suggested, not decided: *Ask me* as the setting a new install starts with, and the cases that always come to a person.
