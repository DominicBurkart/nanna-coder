use super::{verify, ConflictError, MergeState, Operation, Origin, ResultSource, Verdict};
use clap::{Parser, ValueEnum};
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

const FAILURE: u8 = 2;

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

fn check(args: Args) -> Result<Verdict, ConflictError> {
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

fn report(error: impl std::fmt::Display, err: &mut impl Write) -> u8 {
    let _ = writeln!(err, "conflict-verify: {error}");
    FAILURE
}

pub fn run<I, T>(argv: I, out: &mut impl Write, err: &mut impl Write) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args = match Args::try_parse_from(argv) {
        Ok(args) => args,
        Err(usage) if usage.use_stderr() => {
            let _ = write!(err, "{}", usage.render());
            return FAILURE;
        }
        Err(help) => {
            let _ = write!(out, "{}", help.render());
            return 0;
        }
    };
    let verdict = match check(args) {
        Ok(verdict) => verdict,
        Err(error) => return report(error, err),
    };
    let printed = serde_json::to_writer_pretty(&mut *out, &verdict)
        .map_err(std::io::Error::from)
        .and_then(|()| writeln!(out));
    match printed {
        Ok(()) => u8::from(verdict.blocked),
        Err(error) => report(error, err),
    }
}

pub fn main() -> ExitCode {
    ExitCode::from(run(
        std::env::args_os(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    ))
}
