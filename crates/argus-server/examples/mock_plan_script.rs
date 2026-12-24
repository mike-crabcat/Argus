//! Writes the demo house's picture and the scripted model conversation that
//! draws it, to demo plan import with the mock provider (see
//! `argus_server::plan_import::demo`):
//!
//!     cargo run -p argus-server --example mock_plan_script /tmp/x
//!
//! then, in a test config only:
//!
//!     [agent]
//!     provider = "mock"
//!     model = "mock"
//!     mock_script = "/tmp/x/mock.json"
//!
//! start argus with ARGUS_TEST_MOCK_AGENT=1, and import /tmp/x/plan.png.

use argus_server::plan_import::demo;

fn main() -> std::io::Result<()> {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).unwrap_or(".".into()));
    std::fs::write(dir.join("plan.png"), demo::picture())?;
    std::fs::write(dir.join("mock.json"), demo::import_script().to_string())
}
