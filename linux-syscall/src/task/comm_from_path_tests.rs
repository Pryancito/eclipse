//! `comm` after an `execve`: the last component of the path, which is
//! what `ps`, `top` and `/proc/<pid>/comm` show. It had no test at all --
//! turning the `rsplit` into a `split` passed green, and that answers the
//! **first** component, so every absolute path would have named the
//! process the empty string.

use super::comm_from_path;

#[test]
fn the_name_is_the_last_component_of_the_path() {
    assert_eq!(comm_from_path("/bin/ls"), "ls");
    assert_eq!(comm_from_path("/usr/lib/firefox/firefox"), "firefox");
    // A bare name is already the name.
    assert_eq!(comm_from_path("ls"), "ls");
    // A relative path is the same question.
    assert_eq!(comm_from_path("./a.out"), "a.out");
    assert_eq!(comm_from_path("../bin/sh"), "sh");
}

#[test]
fn the_odd_shapes_answer_something_rather_than_panicking() {
    // These are paths `execve` would refuse, but this runs on whatever
    // reached it, so none of them may be a panic.
    assert_eq!(comm_from_path(""), "");
    assert_eq!(comm_from_path("/"), "");
    assert_eq!(comm_from_path("/bin/"), "");
}
