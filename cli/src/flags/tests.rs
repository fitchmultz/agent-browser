mod arguments;
mod config;
mod environment;

fn args(input: &str) -> Vec<String> {
    input.split_whitespace().map(String::from).collect()
}
