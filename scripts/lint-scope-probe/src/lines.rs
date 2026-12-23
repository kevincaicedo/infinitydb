//! One thread writes a node's standard error, and every exit waits for its last
//! line (`inf_runtime::lines`): each macro that prints draws the crate root's
//! deny, and standard error's handle and std's exit draw their entries, at one
//! plant each. Compile only.

pub fn eprints() {
    eprintln!("a line"); // PLANT clippy::print_stderr
}

pub fn eprints_a_part() {
    eprint!("a part"); // PLANT clippy::print_stderr
}

pub fn prints() {
    println!("a line"); // PLANT clippy::print_stdout
}

pub fn prints_a_part() {
    print!("a part"); // PLANT clippy::print_stdout
}

pub fn handle() {
    let _ = std::io::stderr(); // PLANT clippy::disallowed_methods std::io::stderr
}

pub fn handle_by_another_name() {
    use std::io::stderr as output;
    let _ = output(); // PLANT clippy::disallowed_methods std::io::stderr
}

pub fn exits() {
    std::process::exit(1); // PLANT clippy::disallowed_methods std::process::exit
}

pub fn exits_as_a_value() {
    let _: fn(i32) -> ! = std::process::exit; // PLANT clippy::disallowed_methods std::process::exit
}

pub fn formats() -> String {
    format!("line {} handed over", 1) // CONTROL
}
