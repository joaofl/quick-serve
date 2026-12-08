// Headless binary: no GUI dependencies

use log::LevelFilter;

use quick_serve::utils::logger::*;
use quick_serve::*;

use clap::Parser;

#[tokio::main]
async fn main() {
    let cli_args = Cli::parse();

    let log_level = MyLogger::level_for_verbosity(cli_args.verbose);
    log::set_boxed_logger(Box::new(MyLogger::new(log_level, false))).unwrap();
    log::set_max_level(LevelFilter::Trace);

    // Define the channel used to control the servers
    let channel: DefaultChannel<CommandMsg> = Default::default();
    server_starter_receiver(&channel);
    setup_ctrlc_handler(channel.sender.clone());

    // Blocks until it is time to exit, then exits
    server_starter_sender(&cli_args, &channel);
}
