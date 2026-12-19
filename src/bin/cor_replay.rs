//! Replay only a checked RC2 handoff. No optimization targets are accepted.
use ddd::{
    parser,
    problem::{DelayCostType, DelayMeasurementType},
    solvers::ddd::bound_search,
};
use std::{
    fs::{self, File},
    io::Write,
    path::PathBuf,
};
use structopt::StructOpt;

#[derive(StructOpt)]
struct Opt {
    #[structopt(long, parse(from_os_str))]
    instance: PathBuf,
    #[structopt(long)]
    objective: String,
    #[structopt(long)]
    timeout: u32,
    #[structopt(long)]
    threshold_policy: String,
    #[structopt(long)]
    rc2_warmup_seconds: u32,
    #[structopt(long)]
    incumbent_polish_checks: usize,
    #[structopt(long)]
    threshold_session: String,
    #[structopt(long, parse(from_os_str))]
    handoff: PathBuf,
    #[structopt(long, parse(from_os_str))]
    output: PathBuf,
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let opt = Opt::from_args();
    let init: serde_json::Value = serde_json::from_slice(&fs::read(&opt.handoff)?)?;
    if opt.timeout != 2400
        || opt.threshold_policy != "close-upper"
        || opt.rc2_warmup_seconds != 60
        || opt.incumbent_polish_checks != 0
        || init["objective"] != opt.objective
        || init["name"].as_str() != opt.handoff.file_stem().and_then(|s| s.to_str())
    {
        return Err("unexpected replay settings".into());
    }
    let session = bound_search::ThresholdSession::parse(&opt.threshold_session)?;
    let objective = match opt.objective.as_str() {
        "infsteps180" => DelayCostType::InfiniteSteps180,
        "cont" => DelayCostType::Continuous,
        _ => return Err("unsupported objective".into()),
    };
    let (named, _) = parser::read_txt_file(
        opt.instance.to_str().ok_or("invalid instance path")?,
        DelayMeasurementType::FinalStationArrival,
        false,
        None,
        |_| {},
    );
    let mut trace = File::create(opt.output.with_extension("trace.jsonl"))?;
    let result = bound_search::replay_thresholds(
        &named.problem,
        objective,
        session,
        &init,
        |query, lower, upper| {
            writeln!(
                trace,
                "{}",
                serde_json::json!({"query":query,"lb":lower,"ub":upper})
            )
            .unwrap();
            trace.flush().unwrap();
        },
    )
    .map_err(|e| format!("{:?}", e))?;
    fs::write(&opt.output, serde_json::to_vec_pretty(&result)?)?;
    Ok(())
}
