//! The exploratory loop: once a day an agent tries a sandbox build of `main` the way a user would, and the bugs that reproduce
//! twice and are not already known reach `Bug review`, where a person judges them. Everything lives in the tracker: a run is
//! one work item, a bug is one work item, and every step ends in a `**Factory · …**` record, so a killed pass resumes and
//! repeats nothing. `rules` holds the pure rules.

pub mod rules;

pub mod answers;
pub mod crawl;
pub mod dedupe;
pub mod driver;
pub mod file;
pub mod linear_env;
pub mod pass;
pub mod replay;
pub mod session;
pub mod text;
pub mod verdicts;
