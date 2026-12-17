use super::*;

#[test]
fn filter_shape() {
    let f = build_filter();
    assert!(f.len() < 255, "jump offsets are u8");
    assert_eq!(f[0].code, BPF_LD_W_ABS);
    assert_eq!(f[0].k, OFF_ARCH);
    assert_eq!(f.last().unwrap().k, RET_ALLOW);
    // Every denied syscall has its own compare + errno return.
    let compares = f.iter().filter(|i| i.code == BPF_JEQ_K && i.jt == 0 && i.jf == 1).count();
    assert!(compares >= denied_syscalls().len());
    assert!(denied_syscalls().iter().any(|(n, _)| *n == "ptrace"));
}
