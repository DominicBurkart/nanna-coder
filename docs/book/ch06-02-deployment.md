# Planning a rollout

A deploy template, `.nanna/deploy.toml`, says how a service should be rolled
out. Nanna checks it and prints the plan. It cannot deploy it: there is no
connection to a real registry, platform or health source yet.

## Write a template

In the [example repository](ch06-00-change-impact.md#an-example-repository):

```console
$ nanna deploy init --risk edge
Wrote /home/you/nanna-quickstart/shop/.nanna/deploy.toml
```

The file it writes:

```toml
[target]
kind = "container-registry+serverless"
registry = "registry.example.invalid/ns"
image = "app"
environments = ["sandbox", "staging", "production"]

[risk]
class = "edge"

[rollout]
strategy = "gradual"
steps = [10, 50, 100]
min_step_duration = "8h"
windows = "business-hours"

[health]
endpoints = ["/health/v1"]
error_rate_max = 0.01
latency_p99_max_ms = 800
bake_time = "30m"

[rollback]
automatic = true
on_breach = "rollback"
retain_for = "1d"

[shadow]
enabled = false
mirror_percent = 0
compare = ["status", "latency"]
max_divergence = 0.05
```

In a repository with an effects manifest, an invalid `.nanna/deploy.toml` also
makes `nanna impact` and delegated tasks fail.

Keep these values for the walkthrough. For your own service, edit `registry`,
`image`, `environments` and the health `endpoints`. The risk class sets the least cautious rollout nanna accepts:

| Class | Strategies | Steps, at least | Steps × `min_step_duration`, at least |
| --- | --- | --- | --- |
| `unused` | any | 1 | none |
| `internal` | `blue-green`, `gradual`, `shadow-then-gradual` | 1 | none |
| `edge` | `gradual`, `shadow-then-gradual` | 3 | 1 day |
| `core` | `gradual`, `shadow-then-gradual` | 7 | 7 days |

## Print the plan

```console
$ nanna deploy plan --env staging
deploy plan: registry.example.invalid/ns/app -> staging
risk class: edge | strategy: gradual | lease: deploy:you/shop/app:staging
  1. traffic 10%    hold 8h     bake 30m    requires: lease-held(deploy:you/shop/app:staging), health-ok
  2. traffic 50%    hold 8h     bake 30m    requires: lease-held(deploy:you/shop/app:staging), health-ok
  3. traffic 100%   hold 8h     bake 30m    requires: lease-held(deploy:you/shop/app:staging), health-ok
minimum total: 1d 1h 30m
```

- Each numbered line is a step with its share of traffic.
- **hold** is the step's `min_step_duration`, and **bake** is the `bake_time`
  during which health is watched.
- The **lease** is a lock that stops two rollouts of one image to the same
  environment from overlapping.
- **health-ok** means the `[health]` limits are met.

`--env` defaults to `production`. Production also needs the time window the
template names, and you define windows on your machine, not in the repository:

```console
$ nanna deploy plan
Error: HostWindowsMissing { window: "business-hours" }
```

Filename: ~/.config/nanna/windows.toml

```toml
[[window]]
name = "business-hours"
timezone = "Europe/Paris"
days = ["mon", "tue", "wed", "thu"]
start = "09:00"
end = "16:00"
applies_to = ["production"]
```

`nanna deploy plan` now succeeds, and each step also requires
`window-open(business-hours)`. Any environment name other than `sandbox`,
`staging`, `stage`, `dev`, `development`, `test`, `testing`, `qa`, `preview` or
`local` is treated as production.

## Use an impact score

Instead of a fixed class, you can derive it from the score that `nanna impact`
prints. You pass the score in yourself. Replace the `[risk]` table with:

```toml
[risk]
class = "derived"

[risk.thresholds]
internal = 10
edge = 17
```

A score takes the highest class whose threshold it reaches, and is `unused`
below them all. `nanna deploy plan --score 18` reports `risk class: edge`, and
`--score 0` reports `unused`. Only that label changes. The steps come from
`[rollout]`, which must satisfy the highest class your thresholds can produce.

## Simulate it

`--fake` runs the plan against a stand-in target that is always healthy, on a
simulated clock. It shows no breach or rollback.

```console
$ nanna deploy run --env staging --image registry.example.invalid/ns/app:v2 --fake
started  rollout-ea4d5e060b94403fa5e5b7847cc5d8fb  staging  registry.example.invalid/ns/app:previous -> registry.example.invalid/ns/app:v2  traffic 0%  state: pending
finished rollout-ea4d5e060b94403fa5e5b7847cc5d8fb  staging  registry.example.invalid/ns/app:previous -> registry.example.invalid/ns/app:v2  traffic 100%  state: complete
$ nanna deploy run --env staging --image registry.example.invalid/ns/app:v2
Error: "no production target adapter and health source are wired yet; run with --fake for a dry run"
```

A production simulation also prints a `parked` line each time it waits for the
window.

## Rollout controls

In normal use these have nothing to act on yet: `run` only simulates, and
simulations log to a temporary directory.

| Command | Effect |
| --- | --- |
| `deploy status [id]` | List rollouts, or one with its history |
| `deploy halt <id>` | Stop at the current traffic split |
| `deploy release <id>` | Free the deploy lease of a halted rollout |
| `deploy roll-forward <id> --image <image> --pr <pr> --fake` | Simulate restarting a halted rollout from the first step with a fixed image; the recorded rollout stays halted |

They read `rollouts.jsonl`, next to the
[queue file](appendix-03-files-and-environment.md), or the file named by
`NANNA_ROLLOUT_PATH`. `release` also refuses to run
outside an interactive terminal or inside an agent session. The `nanna` command
that the installer writes does not pass a terminal into its container, so
`release` is always refused there.

Next: [Appendix](appendix-00.md)
