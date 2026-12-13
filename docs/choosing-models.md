# Choosing a model first

**Status: an idea of the user's, written down as a design (2026-12-13). Not built, and the questions at the end are open.**

The aim: you pick a model, such as Opus. Every provider that has it offers it with its price. You put them in order, and a card works down that order: for example
the credit that comes with a Claude plan first, then Nous.

## What there is today

In Settings you enter a provider's address and pick from its models ([settings.md](settings.md)). A card names one choice, and if that fails, the card stops. Already there: providers list their
models, with context size and price where the provider publishes it, and the call log records the provider, model and cost of every call.

Missing: a Claude provider plugin, one view over all providers, an order, and a way to tell "the credit is used up" from other errors.

## How it would work

1. You search for a model. Wyrtloom asks all providers that are turned on.
2. Each that has it is shown with its price **per million tokens, in and out**, its context size, and who gets to see your files.
3. You put those you want in order, with a spending limit for each if you like, and give it a name, such as `opus`.
4. Cards choose `opus`.

```toml
[[provider_choice]]
id = "opus"

[[provider_choice.from]]
name  = "claude"
model = "claude-opus-5-5"

[[provider_choice.from]]
name  = "nous"
base_url  = "https://inference-api.nousresearch.com/v1"
model     = "anthropic/claude-opus-5.5"
limit_usd = 20   # for each month
```

**The same model has different names.** It is `claude-opus-5-5` at Claude and `anthropic/claude-opus-5.5` at Nous. Wyrtloom can suggest what belongs together, but you confirm it. Nous also
lists `:batch` versions, which answer later, and `-latest` names, whose model changes. Neither is suggested as the same model.

**The price does not decide here.** On 2026-12-13 Nous and Claude both ask $4 in and $20 out per million tokens for Opus 5.5. What differs is whose money it is. Claude's list of models has no prices, so that plugin has to
keep a table of its own, with the date it was checked.

## What "Claude credit" can be

| Kind | Usable here? |
|---|---|
| **Monthly API credit** of Max, Ultra and Team plans: $100, $200, and up to $500 | **Yes.** It is claimed once by linking a Claude Console account, and then used with an API key from there. What is left at the end of a month is lost, which is a good reason to use it first |
| Credit bought in the Console | Yes, with the same key |
| The plan's ordinary usage limits, as in Claude Code | Not directly. It needs Claude's Agent SDK, which brings its own tools for files and commands. Like Hermes it would need special care, so not at first |

Pro plans have no monthly API credit.

**Important:** if that Console account also holds bought credit, or reloads by itself, Claude goes on and spends that when the monthly credit ends. It gives no error, so Wyrtloom would not move on to Nous. To use only the free
credit, have no bought credit there and turn off auto-reload, or set a limit here.

## When it moves on

Only when a provider says that the money is used up, or your limit for it is reached.

| What happens | What the card does |
|---|---|
| Credit used up | Goes to the next in the order |
| Your limit here reached | The same |
| Too many requests just now | Waits and tries the same one again |
| Key wrong or expired | Stops and says so. Moving on would hide it and cost money |
| No answer, or an error of the provider | Tries again, then stops |
| A spending limit that you set at the provider | Stops: you wanted it to |
| Nothing left in the order | Stops and says so |

Telling these apart is the plugin's job, with a new `ProviderError::UsedUp`. Claude documents three answers for money: `402 billing_error`, `429` with the code
`enforced_spend_limit_reached`, and `400` for a limit you set yourself. For an empty balance it documents only the text ("Your credit balance is too low…"), not the status, so that has to be
tried before building. Nous refuses a key without funds in the same way as a wrong key, so there too the two must first be told apart.

**During a card:** it moves on between two calls, and the conversation goes along, as Wyrtloom keeps it. Anything that only one provider understands, such as Claude's signed thinking blocks, must be left out.
The card shows where it went on and why, and the log has the provider of each call. An empty provider is tried again after an hour, so that new credit is noticed.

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

**Limits:** Wyrtloom counts only its own calls, so other programs using the same key are not in its sums. The cost is worked out from listed prices and can differ from the bill. One call can go past a limit.

## Steps

1. Show prices per million tokens, and search for a model across all providers that are on.
2. The Claude plugin, `wyrtloom-provider-claude`, in a repository of its own.
3. `UsedUp`, the order and the limits.

## Questions

1. **Which Claude credit do you mean:** the monthly API credit of a Max, Ultra or Team plan, or bought credit? I designed for the first.
2. **Should a card move on by itself, or ask first?** I suggest by itself, with a monthly limit for each place that costs money.
3. **May an order hold different models,** such as Sonnet after Opus? I suggest not at first, as the quality of the work would change without you noticing.

## Sources

- [API credits for Max, Ultra, and Team plans](https://platform.claude.com/docs/en/about-claude/api-credits-for-subscribers)
- [Use the Claude Agent SDK with your Claude plan](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan)
- [Claude API errors](https://platform.claude.com/docs/en/api/errors)
- Nous prices: its list of models, read on 2026-12-13
