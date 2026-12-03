//! What a call answers: the forms an entry declares (`form`), its result
//! keys (`keys`), the one place that makes the short and the long form
//! (`shape`), the refusal every front end answers (`refusal`), the
//! doctors' shared answer (`doctor`) and the shell words of a remedy's step
//! (`argv`).
pub(crate) mod argv;
pub(crate) mod doctor;
pub mod form;
pub mod keys;
pub mod refusal;
pub mod shape;
pub(crate) mod verify;
