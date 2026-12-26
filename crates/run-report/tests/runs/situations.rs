use crate::run::*;
use cam_recorder_run_report::*;

#[test]
fn a_whole_run_is_complete() {
    let mut run = Run::start();
    run.record("a", End::Valid);
    run.reject("writer_busy");
    run.stop();
    let report = run.report();
    println!("{}", report.text());
    println!(
        "{}",
        report.json(&std::collections::BTreeMap::<String, u8>::new())
    );
    assert_eq!(report.outcome(), Outcome::Complete);
}
#[test]
fn all() {
    let mut run = Run::start();
    run.record("a", End::Valid);
    run.record("b", End::Invalid);
    run.tune();
    run.record("c", End::Incomplete);
    run.recover();
    run.record("d", End::Failed);
    run.stop();
    let report = run.report();
    println!("{}", report.text());
    assert_eq!(report.outcome(), Outcome::Explained);
}
