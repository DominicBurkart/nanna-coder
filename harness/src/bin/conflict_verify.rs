use clap::{Parser, ValueEnum};
use harness::conflict::{
    verify, ConflictError, MergeState, Operation, Origin, ResultSource, Verdict,
};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Clone, Copy, ValueEnum)]
enum OperationArg {
    Merge,
    CherryPick,
    Rebase,
}

impl From<OperationArg> for Operation {
    fn from(operation: OperationArg) -> Self {
        match operation {
            OperationArg::Merge => Operation::Merge,
            OperationArg::CherryPick => Operation::CherryPick,
            OperationArg::Rebase => Operation::Rebase,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum OriginArg {
    Resolver,
    External,
}

impl From<OriginArg> for Origin {
    fn from(origin: OriginArg) -> Self {
        match origin {
            OriginArg::Resolver => Origin::Resolver,
            OriginArg::External => Origin::External,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "conflict-verify",
    about = "Check a merge conflict resolution and print a JSON verdict. Exit status: 0 when no blocking level failed, 1 when one failed, 2 on error. A pass only means that no problem was found at the levels run."
)]
struct Args {
    #[arg(long, default_value = ".")]
    repo: PathBuf,

    #[arg(
        long,
        requires = "theirs",
        help = "Our commit; the merge in progress is used when omitted"
    )]
    ours: Option<String>,

    #[arg(
        long,
        requires = "ours",
        help = "Their commit, or the commit being picked"
    )]
    theirs: Option<String>,

    #[arg(long, value_enum, default_value = "merge", requires = "ours")]
    operation: OperationArg,

    #[arg(
        long,
        help = "Committed result to check instead of the index and worktree"
    )]
    result: Option<String>,

    #[arg(
        long,
        value_enum,
        default_value = "resolver",
        help = "Who produced the result; scope findings block only for the resolver"
    )]
    origin: OriginArg,
}

fn run(args: Args) -> Result<Verdict, ConflictError> {
    let state = match (&args.ours, &args.theirs) {
        (Some(ours), Some(theirs)) => {
            MergeState::from_revs(&args.repo, args.operation.into(), ours, theirs)?
        }
        _ => MergeState::detect(&args.repo)?,
    };
    let source = args
        .result
        .map_or(ResultSource::WorkTree, ResultSource::Commit);
    verify(&args.repo, &state, &source, args.origin.into())
}

fn main() -> ExitCode {
    let verdict = match run(Args::parse()) {
        Ok(verdict) => verdict,
        Err(error) => {
            eprintln!("conflict-verify: {error}");
            return ExitCode::from(2);
        }
    };
    match serde_json::to_string_pretty(&verdict) {
        Ok(json) => println!("{json}"),
        Err(error) => {
            eprintln!("conflict-verify: {error}");
            return ExitCode::from(2);
        }
    }
    ExitCode::from(u8::from(verdict.blocked))
}
