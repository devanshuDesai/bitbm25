//! Prints a HashMap's iteration order: random run to run, the same every run under fixseed.dylib.
fn main() {
    let m: std::collections::HashMap<u32, ()> = (0..8).map(|i| (i, ())).collect();
    println!("{:?}", m.keys().collect::<Vec<_>>());
}
