//! The exploratory loop: once a day an agent tries a sandbox build of `main` the way a user would, and the bugs that reproduce
//! twice and are not already known reach `Bug review`, where a person judges them. Everything lives in the tracker: a run is
//! one work item, a bug is one work item, and every step ends in a `**Factory · …**` record, so a killed pass resumes and
//! repeats nothing. `rules` holds the pure rules.

// Nothing outside its tests calls the rules until the pass is built on them (the last task of the stage removes this).
#[cfg_attr(not(test), allow(dead_code))]
pub mod rules;

// Nothing outside its tests calls these until the pass is built on them (the last task of the stage removes the allowance).
pub mod crawl;
#[cfg_attr(not(test), allow(dead_code))]
pub mod driver;
pub mod linear_env;
pub mod pass;
#[cfg_attr(not(test), allow(dead_code))]
pub mod session;
pub mod text;
