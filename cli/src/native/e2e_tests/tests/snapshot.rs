mod cursor;
mod diff;
mod modal;
mod navigation;
mod recovery;
mod refs;
mod selector;

fn snapshot_line_has_ref(snapshot: &str, label: &str) -> bool {
    snapshot
        .lines()
        .find(|l| l.contains(label))
        .is_some_and(|l| l.contains("ref=e"))
}
