use anyhow::Result;

fn main() -> Result<()> {
    agy_session_selector::run_from_args(std::env::args().skip(1))
}
