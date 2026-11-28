use std::{path::PathBuf, sync::OnceLock};

use clap::{Arg, ArgMatches, Command};

use crate::core::{
    admin_user::reset_admin_password,
    service::{install_service, remove_service},
};

pub fn load_command_line_args() -> ArgMatches {
    // Parse command line args
    Command::new("Gruxi")
        .version(env!("CARGO_PKG_VERSION"))
        .allow_external_subcommands(true)
        .arg(
            Arg::new("opmode")
                .short('o')
                .long("opmode")
                .help("Mode of operation")
                .value_parser(["DEV", "DEBUG", "PRODUCTION", "ULTIMATE"]),
        )
        .arg(
            Arg::new("reset-admin-password")
                .long("reset-admin-password")
                .help("Reset the admin password and exit")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("config")
                .short('c')
                .long("config")
                .help("Import specified configuration file and start the server")
                .value_parser(clap::value_parser!(PathBuf)),
        )
        .arg(
            Arg::new("export-configuration")
                .short('e')
                .long("export-conf")
                .help("Export the configuration to a file and exit")
                .value_parser(clap::value_parser!(PathBuf)),
        )
        .arg(
            Arg::new("import-configuration")
                .short('i')
                .long("import-conf")
                .help("Import the configuration from a file and exit")
                .value_parser(clap::value_parser!(PathBuf))
                .value_parser(validate_existing_file),
        )
        .arg(
            Arg::new("validate-configuration")
                .long("validate-conf")
                .help("Validate the configuration from a file and exit")
                .value_parser(clap::value_parser!(PathBuf))
                .value_parser(validate_existing_file),
        )
        .arg(
            Arg::new("disable-admin-portal")
                .long("disable-admin-portal")
                .help("Disable the admin portal")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("benchmark")
                .long("bench")
                .help("--bench flag for benchmarking purposes")
                .hide(true)
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("install-service")
                .long("install-service")
                .help("Install Gruxi as a system service and exit")
                .hide(cfg!(not(target_os = "windows"))) // This option is only relevant on Windows, so hide it on other platforms
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("remove-service")
                .long("remove-service")
                .help("Remove Gruxi system service and exit")
                .hide(cfg!(not(target_os = "windows"))) // This option is only relevant on Windows, so hide it on other platforms
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("service")
                .long("service")
                .help("Run as a system service (used internally by the service subsystem)")
                .hide(true)
                .action(clap::ArgAction::SetTrue),
        )
        .get_matches()
}

fn validate_existing_file(s: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(s);
    if !path.exists() {
        return Err(format!("Path does not exist: {}", s));
    }
    if !path.is_file() {
        return Err(format!("Path is not a file: {}", s));
    }
    Ok(path)
}

pub fn cmd_get_operation_mode() -> String {
    let cli = get_command_line_args();
    cli.get_one::<String>("opmode").map(|s| s.to_string()).unwrap_or("".to_string())
}

pub fn cmd_should_reset_admin_password() -> bool {
    let cli = get_command_line_args();
    cli.get_flag("reset-admin-password")
}

pub fn cmd_disable_admin_portal() -> bool {
    let cli = get_command_line_args();
    cli.get_flag("disable-admin-portal")
}

pub fn check_for_command_line_actions() {
    let cli = get_command_line_args();

    if cmd_should_reset_admin_password() {
        let random_password_result = reset_admin_password();

        match random_password_result {
            Ok(random_password) => {
                println!("Password changed for user 'admin' to: {}", random_password);
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("Failed to reset admin password: {}", e);
                std::process::exit(1);
            }
        }
    }

    // Handle service install/remove before anything else
    if cli.get_flag("install-service") {
        install_service();
        std::process::exit(0);
    }
    if cli.get_flag("remove-service") {
        remove_service();
        std::process::exit(0);
    }
}

static COMMAND_LINE_ARGS_SINGLETON: OnceLock<ArgMatches> = OnceLock::new();

pub fn get_command_line_args() -> &'static ArgMatches {
    COMMAND_LINE_ARGS_SINGLETON.get_or_init(load_command_line_args)
}
