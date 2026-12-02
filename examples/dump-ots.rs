//! Dev utility: parse an .ots and print its structure.

use opentimestamps::attestation::Attestation;
use opentimestamps::ser::DetachedTimestampFile;
use opentimestamps::timestamp::{Step, StepData};

fn fmt_step(step: &Step, indent: &str, out: &mut String) {
    let label = match &step.data {
        StepData::Fork => "FORK".to_string(),
        StepData::Op(op) => format!("OP {op}"),
        StepData::Attestation(Attestation::Pending { uri }) => format!("PENDING {uri}"),
        StepData::Attestation(Attestation::Bitcoin { height }) => format!("BITCOIN height={height}"),
        StepData::Attestation(Attestation::Unknown { tag, data }) => format!("UNKNOWN tag={:02x?} {:02x?}", tag, data),
    };
    out.push_str(&format!("{indent}{label} (output {})\n", hex::encode(&step.output)));
    for next in &step.next {
        fmt_step(next, &format!("{indent}  "), out);
    }
}

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("usage: dump-ots <file.ots>");
    let bytes = std::fs::read(&path)?;
    let file = DetachedTimestampFile::from_reader(std::io::Cursor::new(&bytes))?;
    println!("start_digest: {}", hex::encode(&file.timestamp.start_digest));
    let mut out = String::new();
    fmt_step(&file.timestamp.first_step, "", &mut out);
    print!("{out}");
    Ok(())
}
