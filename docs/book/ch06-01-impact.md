# Measuring a change

`nanna impact` compares your working tree, including uncommitted and untracked
files, with a git revision. It needs the [manifest](ch06-00-change-impact.md).

Add a migration:

```console
$ echo 'ALTER TABLE orders ADD COLUMN note TEXT;' > migrations/2_note.sql
$ nanna impact --diff HEAD
score: 18
touched: db.orders
downstream: http.POST /checkout
concerns: availability (6), revenue (10)
evidence:
  [sql] migrations/2_note.sql write db.orders: ALTER orders
```

- **touched** assets are written by the change.
- **downstream** assets read a touched one, directly or through others.
- **score** adds up the concern weights of both. The weight is halved, rounding
  down, for each `reads` step away from the change. Here `db.orders` counts 10,
  and the endpoint counts half of 16.

Now remove the migration and change the body of the handler instead. The `sed`
command is for GNU sed; you can also edit the file by hand:

```console
$ rm migrations/2_note.sql
$ sed -i 's/Ok()/Accepted()/' src/lib.rs
$ nanna impact --diff HEAD
score: 16
touched: http.POST /checkout
downstream: (none)
concerns: availability (6), revenue (10)
evidence:
  [paths] src/lib.rs write http.POST /checkout: path is covered by an owner glob or declared site
  [routes] src/lib.rs write http.POST /checkout: handler changed for POST /checkout (handler `checkout`)
$ git checkout src/lib.rs
```

To score a whole branch, compare with the commit where it left `main`:
`nanna impact --diff "$(git merge-base main HEAD)"`. `--diff main` would also
count what `main` has gained since. `--json` prints the result for scripts.

## A score of 0 does not mean safe

It means nothing was recognised:

```console
$ echo 'remember the refunds' > notes.txt
$ nanna impact --diff HEAD
score: 0
touched: (none)
downstream: (none)
concerns: (none)
$ rm notes.txt
```

Nanna matches changes to assets in these ways:

- a changed file matches an `owners` glob
- SQL in a `.sql` file (the whole file is read) or in a `sqlx::query!` string
  writes a table
- an actix handler or route registration changes

A table that a query only reads appears as evidence and adds nothing by itself.
Anything else scores nothing, without a warning.

Next: [Planning a rollout](ch06-02-deployment.md)
