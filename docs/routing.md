# Letting a plugin pick the model

**Status: built (2026-12-13).** The contract is `wyrtloom.model_router`, in `crates/core/src/model_router.rs`. The one plugin for it is `wyrtloom-router-switchyard`.

A card can name `auto` as its provider. When it starts, the router picks one of the models that are set up, and the card runs with that.

## How it works

1. A worker starts a card that chose `auto`, and gives the router its title, instructions, files, and whether its work is tested.
2. The router answers with a pick, or with a question for a model. **It calls no model itself.** The host asks the model that the router's settings name, and calls it again with the reply.
3. The pick and the reason go into the card's history. The question is in its call log, and counts towards its limit of calls.

The card keeps its model when it goes on after a question, a stop or a split. Running it anew picks anew. The parts of a split card are each routed on their own.

## Rules

- It may only pick models that its settings name. The host does not start if one does not exist, or is an agent that can run commands, such as Hermes.
- Only cards that chose `auto` are routed. A person can choose a model for a card instead at any time.
- If there is no pick, the card stops and says so. It is not given to the usual model instead.
- Without the plugin, cards that still say `auto` stop too.

## Security review

| Threat | Handling |
|---|---|
| A card's text talks the judge into the dear model, or the cheap one | It can, so name only models you would let any card use, with a `limit_usd` where it costs money |
| A pick gives a card more power | Models that can run commands are refused at the start |
| Instructions go to one more provider | The judge reads the title, instructions and file names, not what is in the files. The choice `auto` says who reads the card |
| A router that asks without end | At most 3 questions for a card, each counted |
| Odd text in the reason | Cleaned, one line, at most 500 characters |

## Building with it

It is left out of a plain build, as `switchyard-libsy` needs Rust 1.96.1 and brings some forty more crates:

```sh
cargo build --release --features switchyard
```

`scripts/install.sh` does that by itself if Rust is new enough. A host built without it does not start while the plugin is turned on.
