# What a change touches

Nanna can tell you which parts of an application a change reaches, and plan how
to roll that change out. This chapter covers:

- `nanna effects`: declare what the repository has at stake (this page)
- [`nanna impact`](ch06-01-impact.md): score a change against that declaration
- [`nanna deploy`](ch06-02-deployment.md): plan a rollout

None of these commands calls a model or needs credentials. Nanna cannot deploy
to real infrastructure yet: rollouts are plans and simulations.

## An example repository

The examples use a repository with one table and one route. Nanna only reads
these files, so nothing has to compile.

```console
$ mkdir -p ~/nanna-quickstart/shop/src ~/nanna-quickstart/shop/migrations
$ cd ~/nanna-quickstart/shop
```

Filename: migrations/1_init.sql

```sql
CREATE TABLE orders (id BIGINT PRIMARY KEY, total_cents BIGINT NOT NULL);
```

Filename: src/lib.rs

```rust
use actix_web::{web, HttpResponse};

async fn checkout() -> HttpResponse {
    HttpResponse::Ok().finish()
}

pub fn routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/checkout", web::post().to(checkout));
}
```

```console
$ git init -b main
$ git remote add origin git@github.com:you/shop.git
$ git add -A
$ git commit -m init
```

## Propose a manifest

The manifest, `.nanna/effects.toml`, lists your **assets** (tables, endpoints,
jobs, external services) and the **concerns** riding on them. `propose` drafts
one from `CREATE TABLE` statements in `migrations/` and from actix routes:

```console
$ nanna effects propose
Wrote /home/you/nanna-quickstart/shop/.nanna/effects.proposed.toml
Review it and move it to .nanna/effects.toml to adopt it; it is never loaded automatically.
```

The draft has four example concerns and assigns none of them to an asset. It
does not guess which endpoint reads which table. In your own repository, edit the
concerns, assign them and add `reads`. For this example, save the following and
delete the proposal:

Filename: .nanna/effects.toml

```toml
[concern.revenue]
weight = 10
description = "Anything on the paid path."

[concern.availability]
weight = 6

[asset."db.orders"]
kind = "table"
concerns = ["revenue"]

[asset."http.POST /checkout"]
kind = "endpoint"
concerns = ["revenue", "availability"]
owners = ["src/lib.rs"]
reads = ["db.orders"]
```

- `weight` is a relative number you choose. `impact` adds it up.
- `kind` is `table`, `endpoint`, `job` or `external`.
- `owners` are file globs relative to the repository root.
- `reads` names the assets this one depends on.
- Keep the `db.<table>` and `http.<METHOD> <path>` names: `impact` uses them to
  match SQL and routes.

`propose` will not overwrite a proposal, and writes nothing once a manifest
exists.

```console
$ rm .nanna/effects.proposed.toml
$ git add -A
$ git commit -m "Add effects manifest"
```

## Check it

Run `graph` from the repository root, or pass `--repo-path`:

```console
$ nanna effects graph
concerns:
  revenue (weight 10): Anything on the paid path.
  availability (weight 6)
assets:
  db.orders [table]
    concerns: revenue
    read by: http.POST /checkout
  http.POST /checkout [endpoint]
    concerns: revenue, availability
    owners: src/lib.rs
    reads: db.orders
```

It also warns about assets with no concerns, assets that nothing reads or owns,
and globs that match no file. `--format mermaid` prints a diagram instead.

The manifest also affects delegated tasks. Their results carry the score of
what they changed, as `blast_radius`, and a manifest that does not parse fails
the task. Tasks cannot edit it, because `.nanna/` is protected.

Next: [Measuring a change](ch06-01-impact.md)
