//! Defaults of contract fields whose sketch gives a value other than empty, zero or false.

pub(crate) fn top_folder() -> String {
    crate::TOP_FOLDER.to_owned()
}

pub(crate) fn default_featuremapchecks_max_bytes() -> i64 {
    4096
}

pub(crate) fn default_improvement_k() -> f64 {
    2.0
}

pub(crate) fn default_junitexpect_tests_min() -> i64 {
    1
}

pub(crate) fn yes() -> bool {
    true
}
