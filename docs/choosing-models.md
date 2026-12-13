# Choosing a model first

**Status: built (2026-12-13), except waiting when there are too many requests. The answers to the design's questions are at the end.**

The aim: you pick a model, such as Opus. Every provider that has it offers it with its price. You put them in order, and a card works down that order: for example
the credit that comes with a Claude plan first, then Nous.

## How it works

1. In Settings, under *Models for cards*, you search for a model. Wyrtloom asks all providers that are in use, and your Claude plan if you are signed in to one.
2. Each that has it is shown with its price **per million tokens, in and out**, its context size, and who gets to see your files.
3. You put those you want in order, with a spending limit for each if you like, and give it a name, such as `opus`.
4. Cards choose `opus`.

```toml
[[provider_choice]]
id       = "opus"
name     = "claude-plan"
base_url = "https://api.anthropic.com"
model    = "claude-opus-5-5"
context_tokens = 200000

[[provider_choice.then]]
name     = "nous"
base_url = "https://inference-api.nousresearch.com/v1"
model    = "anthropic/claude-opus-5.5"
context_tokens = 200000
limit_usd = 20   # whole dollars, for each calendar month (UTC)
```

**All places must have the same model,** going by its name without the part before `/` and with `.` as `-`. In an order, each place that can cost money needs a `limit_usd`. The smallest context size of all is used.

**The same model has different names.** It is `claude-opus-5-5` at Claude and `anthropic/claude-opus-5.5` at Nous. Wyrtloom can suggest what belongs together, but you confirm it. Nous also
lists `:batch` versions, which answer later, and `-latest` names, whose model changes. Neither is suggested as the same model.

**The price does not decide here.** On 2026-12-13 Nous and Claude both ask $4 in and $20 out per million tokens for Opus 5.5. What differs is whose money it is. Claude's list of models has no prices, so that plugin has to
keep a table of its own, with the date it was checked.

## The two ways to Claude

| | `claude-plan` | `claude` |
|---|---|---|
| Uses | The usage limits of your own plan, also Pro | An API key: the monthly API credit of Max, Ultra and Team plans, or bought credit |
| How | Starts Claude Code, without any tools | Anthropic's API |
| Costs | Nothing more, unless extra usage is on in your Claude account | Every call |
| For | You alone, on your own computer. Anthropic does not allow offering plan logins to others | Anyone |

Hermes has a similar plugin, which also puts a proxy between Claude Code and Anthropic that rewrites requests. That is left out here: the documented options are enough, and caching works without it.

As the model gets no tools, it can run nothing, so unlike Hermes it may be in an order.

**With `claude`:** if the account also holds bought credit, or reloads by itself, Claude goes on and spends that when the monthly credit ends, without an error. Set a limit, or have none there.

## When it moves on

Only when a provider says that the money is used up, or your limit for it is reached.

| What happens | What the card does |
|---|---|
| Credit used up, or your plan at its limit | Goes to the next in the order |
| Your limit here reached | The same |
| Too many requests just now | Stops and says so; *Continue* tries again. Waiting by itself is not built |
| Key wrong or expired | Stops and says so. Moving on would hide it and cost money |
| No answer, or an error of the provider | Stops and says so |
| A spending limit that you set at the provider | Stops: you wanted it to |
| Nothing left in the order | Stops and says so |

Telling these apart is the plugin's job, with `ProviderError::UsedUp`. Nous refuses a key without funds in the same way as a wrong key, so if Nous is not the last in an order, the card may stop there instead of going on.

**During a card** it moves on between two calls, and the conversation goes along. The card's model replies show the provider of each, and why one was passed over. A provider without credit is tried again after an hour.

**Limits** are worked out from the call log, for one model at one provider. If the cost of a call there is not known, the limit cannot be kept, so that provider is no longer used that month.

## Rules that stay

- **No provider is used that you did not put in the order.** Today's rule that a card is never quietly run by another provider still holds: the order *is* your choice.
- Each place in it is agreed to like any provider: its address, what it may cost, and that it sees the files on the card.
- A provider that runs commands, such as Hermes, cannot be in an order. Moving on must never give a card more power.

## Security review

| Threat | Handling |
|---|---|
| Free credit ends and real money is spent unnoticed | A limit for each place, a mark on the card, and the order shows which ones cost money |
| Your files go to one more company | Each place is agreed to when you add it, and shown on the card |
| A provider claims that its credit is used up, to push work elsewhere | It can only be pushed to places you chose, within their limits |
| Another model under the same name | You confirm what belongs together. A provider can still lie about what it runs |
| Keys | Only from the environment, as now. Never in the file, the page or the log |

**Limits:** Wyrtloom counts only its own calls, so other programs using the same key are not in its sums. The cost is worked out from listed prices and can differ from the bill. One call can go past a limit, and cards that run side by side can each make one.

## Answers to the questions

1. **Claude credit** was first the monthly API credit. Pro plans have none, so the plan's own limits were added through Claude Code.
2. **A card moves on by itself,** within a monthly limit for each place that costs money.
3. **An order holds only one model,** as the quality of the work would otherwise change without you noticing.

## Not tried

`claude` with a real key, and going on from a plan that has really reached its limit to Nous, which costs money. Both are only tested with stand-ins.

## Sources

- [API credits for Max, Ultra, and Team plans](https://platform.claude.com/docs/en/about-claude/api-credits-for-subscribers)
- [Use the Claude Agent SDK with your Claude plan](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan)
- [Claude API errors](https://platform.claude.com/docs/en/api/errors)
- Nous prices: its list of models, read on 2026-12-13
