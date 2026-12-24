use super::*;
use std::os::unix::process::ExitStatusExt;

/// Set by the parent test, so running the ignored tests doesn't end the run.
const THROW: &str = "MINIQUAD_TEST_THROW";

#[test]
#[ignore = "subprocess fixture; invoked by an_escaped_exception_ends_the_app_with_its_name_and_reason"]
fn throwing_child() {
    if std::env::var_os(THROW).is_none() {
        return;
    }
    unsafe {
        let not_an_encoder: ObjcId = msg_send![class!(NSObject), new];
        draw(not_an_encoder, nil, 3, 1);
    }
}

#[test]
fn an_escaped_exception_ends_the_app_with_its_name_and_reason() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native::apple::metal_calls::tests::throwing_child",
            "--ignored",
            "--nocapture",
        ])
        .env(THROW, "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.signal(), Some(6), "{}", stderr);
    assert!(
        stderr.contains("uncaught exception 'NSInvalidArgumentException'")
            && stderr.contains("drawIndexedPrimitives:"),
        "{}",
        stderr
    );
    assert!(!stderr.contains("cannot unwind"), "{}", stderr);
}
