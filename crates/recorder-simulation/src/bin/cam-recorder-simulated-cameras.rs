//! The camera program for tests, see `cam_recorder_camera_simulation`.

use cam_recorder_camera_simulation::{Board, Script, Step};
use std::{env, io::Read, path::Path};

fn main() {
    if let Ok(after) = env::var("SIMULATED_NO_HELLO_AFTER_OPENS")
        && env::args().next_back().as_deref() == Some("serve")
    {
        let script = Script::from_argument(&env::args().nth(1).unwrap()).unwrap();
        let board = Board::read(Path::new(script.board.as_ref().unwrap())).unwrap();
        if board.calls(Step::Open) == after.parse::<usize>().unwrap() {
            // Wait for the keeper to verify this executable, then quit
            // without answering the recorder's greeting.
            std::io::stdin().read_exact(&mut [0]).unwrap();
            println!("synthetic stdout before greeting");
            eprintln!("synthetic stderr before greeting");
            std::process::exit(5);
        }
    }

    cam_recorder_camera_simulation::run()
}
