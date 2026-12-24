//! A program for the host to start: this test program itself, told to run one
//! ignored test, which plays the program. What the test harness prints around it is
//! no message of the protocols spoken over standard input and output, and their
//! clients pass over it.

/// The command line that runs only `test`, which is named with [`module_path!`].
pub(crate) fn command(test: &str) -> Vec<String> {
    let program = std::env::current_exe().expect("the path of this program");
    let (_crate, test) = test.split_once("::").expect("the path of a test");
    let alone = ["--exact", "--ignored", "--quiet", "--nocapture", "--"];
    let program = program.to_string_lossy();
    let line = [&*program, test].into_iter().chain(alone);
    line.map(str::to_owned).collect()
}

/// What stands behind that command line, for the test that plays the program. A
/// person who runs the ignored tests starts it as well, and tells it nothing.
pub(crate) fn told() -> Option<Vec<String>> {
    let mut line = std::env::args().skip_while(|word| word != "--");
    line.next().map(|_| line.collect())
}
