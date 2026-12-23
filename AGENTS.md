# Agent guide

The rules below are mandatory. Check them before creating a branch and before opening or renaming a pull request. If a name does not match, fix it before going on.

## Branch names

```text
<owner>/<type>-<description>
```

- `<owner>` is the short handle of the person the branch belongs to. An agent uses the handle of the person it works for, and asks when it does not know it.
- `<type>` is one of the values listed under [Types](#types), see [Values outside the lists](#values-outside-the-lists).
- `<description>` says what the branch does, in lowercase words joined by hyphens.

Examples: `alice/feat-join-request`, `alice/fix-webhook-race`, `alice/chore-upgrade-deps`.

A name without the owner or without the type, such as `join-request` or `fix/webhook-race`, is not allowed. Branches created by automation, such as `renovate/*`, are exempt.

Start a new branch from the up to date remote main branch: run `git fetch origin`, then branch from `origin/main`.

## Pull request titles

```text
<type>(<scope>): <summary>
```

- `<type>` is one of the values listed under [Types](#types).
- `<scope>` is one of the values listed under [Scopes](#scopes). It names the crate where the main change of the pull request is. When the change spans several crates, it names the area that is mainly changed, not every area touched. Do not join scopes. Leave it out, together with the parentheses, only when the change has no main area.
- A type or scope outside the lists needs an explanation, see [Values outside the lists](#values-outside-the-lists).
- `<summary>` is a short phrase in English that starts with a verb in the imperative mood, begins with a lowercase letter and has no final period.
- Do not use articles (`a`, `an`, `the`) or other filler words.

| Good | Bad | Why |
|---|---|---|
| `feat(controller): add install manifest` | `feat(controller): add an install manifest` | has an article |
| `fix(cli): hide dependency spans` | `fix(cli): Hid dependency spans.` | not imperative, capital letter, final period |
| `docs: add tracing guide` | `add tracing guide` | has no type |

The first line of each commit message follows the same rule.

## Types

| Type | Use for |
|---|---|
| `feat` | new behavior |
| `fix` | a bug fix |
| `docs` | documentation only |
| `test` | tests only |
| `refactor` | a change of structure that keeps behavior |
| `perf` | a performance improvement |
| `build` | the build system or packaging |
| `ci` | CI workflows |
| `chore` | maintenance that fits no other type, including dependency updates |

## Scopes

| Scope | Covers |
|---|---|
| `sdk` | `crates/adc-sdk` |
| `differ` | `crates/adc-differ` |
| `converter-openapi` | `crates/adc-converter-openapi` |
| `cli` | `crates/adc-cli`, except the ingress server |
| `server` | the ingress server in `crates/adc-cli/src/server` |
| `controller` | `crates/adc-controller` |
| `backend-core` | `crates/adc-backend-core` |
| `apisix` | `crates/adc-backend-apisix` and its tests in `e2e/apisix` |
| `apisix-standalone` | `crates/adc-backend-apisix-standalone` and its tests in `e2e/apisix-standalone` |
| `api7` | `crates/adc-backend-api7` and its tests in `e2e/api7` |
| `backend` | a change that spans several backend crates |
| `release` | versions, release workflows, npm packages and install scripts |
| `docker` | `Dockerfile` and image publishing |
| `deps` | dependency updates |

## Values outside the lists

Use the listed types and scopes. A pull request that uses any other type or scope, in its title or its branch name, must explain in its description why no listed value fits. A pull request without that explanation is closed. The new value does not have to be added to the tables.
