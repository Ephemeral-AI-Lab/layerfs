//! The `workspace` family: 9 calls, one file each (call surface 2.0;
//! `doctor`, Ephemeral-AI-Lab/layerfs#829).
mod cancel;
mod changes;
mod commit;
mod doctor;
mod exec;
mod list;
mod mount;
mod status;
mod unmount;

calls! {
    list::CALL => Direct, Immediate;
    mount::CALL => Direct, Immediate;
    exec::CALL => Direct, Immediate;
    cancel::CALL => Direct, Immediate;
    commit::CALL => Direct, Immediate;
    unmount::CALL => Direct, Immediate;
    status::CALL => Direct, Immediate;
    changes::CALL => Direct, Immediate;
    doctor::CALL => Direct, Cancellable;
}
