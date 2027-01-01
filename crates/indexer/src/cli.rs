use crate::migrate::Action;
use anyhow::{Context, Result, bail, ensure};

pub const USAGE: &str = "asi-chain-indexer [--start-from HEIGHT] | --healthcheck | migrate status|upgrade|baseline | backfill-ca-canary | reindex-transfers | requeue-transfer BLOCK_HASH | backfill-transfer-intents | backfill-finality [--from-height H] [--to-height H] [--batch-size N] [--dry-run]";

#[derive(Debug, PartialEq)]
pub enum Command {
    Serve(Option<i64>),
    Health,
    Help,
    Migrate(Action),
    Repair,
    BackfillCaCanary,
    Requeue(String),
    BackfillIntents,
    Finality {
        from: i64,
        to: Option<i64>,
        batch: i64,
        dry_run: bool,
    },
}

pub fn command(mut args: impl Iterator<Item = String>) -> Result<Command> {
    let Some(first) = args.next() else {
        return Ok(Command::Serve(None));
    };
    let cmd = match first.as_str() {
        "--healthcheck" => Command::Health,
        "-h" | "--help" => Command::Help,
        "--start-from" => {
            let height = args
                .next()
                .context("--start-from requires a height")?
                .parse()?;
            ensure!(height >= 0, "start height must be nonnegative");
            Command::Serve(Some(height))
        }
        "migrate" => {
            let action = match args
                .next()
                .context("migrate requires status, upgrade or baseline")?
                .as_str()
            {
                "status" => Action::Status,
                "upgrade" => Action::Upgrade,
                "baseline" => Action::Baseline,
                _ => bail!("{USAGE}"),
            };
            Command::Migrate(action)
        }
        "backfill-ca-canary" => Command::BackfillCaCanary,
        "reindex-transfers" => Command::Repair,
        "requeue-transfer" => {
            let hash = args
                .next()
                .context("requeue-transfer requires a block hash")?;
            ensure!(!hash.is_empty(), "empty block hash");
            Command::Requeue(hash)
        }
        "backfill-transfer-intents" => Command::BackfillIntents,
        "backfill-finality" => {
            let (mut from, mut to, mut batch, mut dry_run) = (0, None, 16, false);
            while let Some(opt) = args.next() {
                match opt.as_str() {
                    "--from-height" => {
                        from = args
                            .next()
                            .context("--from-height requires a height")?
                            .parse()?
                    }
                    "--to-height" => {
                        to = Some(
                            args.next()
                                .context("--to-height requires a height")?
                                .parse()?,
                        )
                    }
                    "--batch-size" => {
                        batch = args
                            .next()
                            .context("--batch-size requires a size")?
                            .parse()?
                    }
                    "--dry-run" => dry_run = true,
                    _ => bail!("unknown option {opt}"),
                }
            }
            ensure!(
                from >= 0 && to.is_none_or(|v| v >= from) && (1..=256).contains(&batch),
                "invalid finality range or batch size"
            );
            Command::Finality {
                from,
                to,
                batch,
                dry_run,
            }
        }
        _ => bail!("{USAGE}"),
    };
    ensure!(args.next().is_none(), "unexpected arguments: {USAGE}");
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ranges() {
        let parse = |s: &str| command(s.split_whitespace().map(str::to_owned));
        assert_eq!(parse("--start-from 7").unwrap(), Command::Serve(Some(7)));
        assert!(parse("backfill-finality --from-height 4 --to-height 3").is_err());
        assert!(parse("backfill-finality --batch-size 257").is_err());
        assert!(parse("--healthcheck extra").is_err());
        assert_eq!(
            parse("migrate baseline").unwrap(),
            Command::Migrate(Action::Baseline)
        );
        assert_eq!(
            parse("backfill-transfer-intents").unwrap(),
            Command::BackfillIntents
        );
        assert_eq!(
            parse("backfill-ca-canary").unwrap(),
            Command::BackfillCaCanary
        );
        assert!(parse("backfill-ca-canary extra").is_err());
        assert!(parse("migrate").is_err());
        assert!(parse("migrate rollback").is_err());
    }
}
