// expect-error: E0616 `ScriptedProvider` `state`

use bcode::testing::ScriptedProvider;

fn main() {
    let provider = ScriptedProvider::new([]);
    let _state = provider.state;
}
