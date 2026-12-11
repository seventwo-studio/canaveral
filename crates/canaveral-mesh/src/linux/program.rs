//! Small TCX programs assembled from the Linux BPF UAPI, with no build-time
//! clang, object loader or GPL-only helper.
pub const INGRESS: u32 = 46;
pub const EGRESS: u32 = 47;
pub const RELAY_MARK: u32 = 1 << 31;
const MARK: i16 = 8;
pub const STATE_LEN: usize = 48;
/// BPF_PROG_RUN builds an skb from the frame and treats the first 14 bytes as
/// its Ethernet header. The two state values follow it.
const RENEW_HEADER_LEN: usize = 14;
pub const RENEW_FRAME_LEN: usize = RENEW_HEADER_LEN + STATE_LEN * 2;
/// The renewal replaced the state value while the current grant was unexpired.
pub const RENEW_COMMITTED: u32 = 0;
/// The kernel boot clock had reached the current or the proposed deadline.
pub const RENEW_EXPIRED: u32 = 1;
/// The state value differs from the one the renewal was built from.
pub const RENEW_CHANGED: u32 = 2;

/// The synthetic packet for [`renew`]: the expected current value, then the
/// proposed value.
pub fn renewal_frame(current: &[u8; STATE_LEN], next: &[u8; STATE_LEN]) -> [u8; RENEW_FRAME_LEN] {
    let mut frame = [0; RENEW_FRAME_LEN];
    frame[RENEW_HEADER_LEN..][..STATE_LEN].copy_from_slice(current);
    frame[RENEW_HEADER_LEN + STATE_LEN..].copy_from_slice(next);
    frame
}

#[derive(Clone, Copy)]
pub enum Mode {
    Overlay,
    Tag { accepts_relay: bool },
    Release,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Instruction {
    code: u8,
    registers: u8,
    offset: i16,
    immediate: i32,
}

impl Instruction {
    fn new(code: u8, dst: u8, src: u8, offset: i16, immediate: i32) -> Self {
        let registers = if cfg!(target_endian = "little") {
            dst | src << 4
        } else {
            src | dst << 4
        };
        Self {
            code,
            registers,
            offset,
            immediate,
        }
    }
}

pub fn deny() -> Vec<Instruction> {
    // TCX_DROP (2).
    vec![
        Instruction::new(0xb7, 0, 0, 0, 2),
        Instruction::new(0x95, 0, 0, 0, 0),
    ]
}

/// A private, unattached SCHED_CLS program that the adapter invokes once with
/// BPF_PROG_RUN on a [`renewal_frame`]. It replaces the gate state only if the
/// map still holds the expected value and the kernel boot clock, read
/// immediately before the update, is below both the current and the proposed
/// deadline. A renewal therefore never publishes a later deadline under a
/// generation whose grant has already run out, however long the caller
/// stalled after sampling its own clock.
pub fn renew(state: i32) -> Vec<Instruction> {
    const CURRENT: i16 = -104;
    const NEXT: i16 = CURRENT + STATE_LEN as i16;
    let mut code = vec![
        Instruction::new(0xb7, 2, 0, 0, RENEW_HEADER_LEN as i32),
        Instruction::new(0xbf, 3, 10, 0, 0),
        Instruction::new(0x07, 3, 0, 0, i32::from(CURRENT)),
        Instruction::new(0xb7, 4, 0, 0, (STATE_LEN * 2) as i32),
        Instruction::new(0x85, 0, 0, 0, 26), // skb_load_bytes
    ];
    let mut mismatch = Vec::new();
    branch(&mut code, &mut mismatch, 0x55, 0, 0, 0);
    code.push(Instruction::new(0x62, 10, 0, -4, 0));
    lookup(&mut code, state);
    branch(&mut code, &mut mismatch, 0x15, 0, 0, 0);
    for offset in (0..STATE_LEN as i16).step_by(8) {
        code.push(Instruction::new(0x79, 1, 0, offset, 0));
        code.push(Instruction::new(0x79, 2, 10, CURRENT + offset, 0));
        branch(&mut code, &mut mismatch, 0x5d, 1, 2, 0);
    }
    code.extend([
        Instruction::new(0x79, 7, 10, CURRENT, 0),
        Instruction::new(0x79, 8, 10, NEXT, 0),
        Instruction::new(0x85, 0, 0, 0, 125), // ktime_get_boot_ns()
    ]);
    let mut expired = Vec::new();
    branch(&mut code, &mut expired, 0x3d, 0, 7, 0);
    branch(&mut code, &mut expired, 0x3d, 0, 8, 0);
    code.extend([
        Instruction::new(0x18, 1, 1, 0, state), // map fd, ldimm64
        Instruction::new(0, 0, 0, 0, 0),
        Instruction::new(0xbf, 2, 10, 0, 0),
        Instruction::new(0x07, 2, 0, 0, -4),
        Instruction::new(0xbf, 3, 10, 0, 0),
        Instruction::new(0x07, 3, 0, 0, i32::from(NEXT)),
        Instruction::new(0xb7, 4, 0, 0, 2), // BPF_EXIST
        Instruction::new(0x85, 0, 0, 0, 2), // map_update_elem: 0 or -errno
        Instruction::new(0x95, 0, 0, 0, 0),
    ]);
    for (jumps, status) in [(expired, RENEW_EXPIRED), (mismatch, RENEW_CHANGED)] {
        let target = code.len();
        for jump in jumps {
            jump_to(&mut code, jump, target);
        }
        code.push(Instruction::new(0xb7, 0, 0, 0, status as i32));
        code.push(Instruction::new(0x95, 0, 0, 0, 0));
    }
    code
}

pub fn admit(mode: Mode, state: i32, relay: i32) -> Vec<Instruction> {
    admission_program(mode, state, relay, true)
}

fn admission_program(mode: Mode, state: i32, relay: i32, check_relay: bool) -> Vec<Instruction> {
    let mut code = vec![
        Instruction::new(0xbf, 6, 1, 0, 0),   // r6 = packet
        Instruction::new(0x85, 0, 0, 0, 125), // ktime_get_boot_ns()
        Instruction::new(0xbf, 7, 0, 0, 0),   // r7 = now
        Instruction::new(0x62, 10, 0, -4, 0), // key = 0
    ];
    lookup(&mut code, state);
    let mut drops = vec![];
    branch(&mut code, &mut drops, 0x15, 0, 0, 0); // absent rule
    code.push(Instruction::new(0x79, 1, 0, 0, 0)); // deadline
    branch(&mut code, &mut drops, 0x3d, 7, 1, 0); // now >= deadline
    code.extend([
        Instruction::new(0x79, 1, 0, 8, 0),  // gate epoch
        Instruction::new(0x79, 2, 0, 16, 0), // enforced epoch
    ]);
    branch(&mut code, &mut drops, 0x5d, 1, 2, 0);
    code.extend([
        Instruction::new(0x79, 1, 0, 24, 0), // enforced revision
        Instruction::new(0x79, 2, 0, 32, 0), // required revision
    ]);
    branch(&mut code, &mut drops, 0xad, 1, 2, 0);
    if !matches!(mode, Mode::Overlay) {
        code.push(Instruction::new(0x61, 8, 0, 40, 0)); // generation
        code.push(Instruction::new(0x61, 9, 6, MARK, 0)); // incoming mark
        let mut to_plain = None;
        let mut to_pass = None;
        if !check_relay {
            // Fixture mutation: relay marks jump to release. Ordinary marks
            // still fall through to the generation check.
            to_pass = Some(code.len());
            code.push(Instruction::new(0x45, 9, 0, 0, RELAY_MARK as i32));
        } else if !matches!(
            mode,
            Mode::Tag {
                accepts_relay: false
            }
        ) {
            // High-bit marks are local relay permits; other frames take the
            // ordinary generation path. This JSET skips the plain-path jump.
            code.push(Instruction::new(0x45, 9, 0, 1, RELAY_MARK as i32));
            to_plain = Some(code.len());
            code.push(Instruction::new(0x05, 0, 0, 0, 0));
            code.push(Instruction::new(0x63, 10, 9, -4, 0));
            lookup(&mut code, relay);
            branch(&mut code, &mut drops, 0x15, 0, 0, 0);
            code.push(Instruction::new(0x79, 1, 0, 0, 0)); // relay deadline
            branch(&mut code, &mut drops, 0x3d, 7, 1, 0);
            code.push(Instruction::new(0x61, 1, 0, 8, 0)); // relay generation
            branch(&mut code, &mut drops, 0x5d, 1, 8, 0);
            to_pass = Some(code.len());
            code.push(Instruction::new(0x05, 0, 0, 0, 0));
        }
        let plain = code.len();
        match mode {
            Mode::Tag { .. } => code.push(Instruction::new(0x63, 6, 8, MARK, 0)),
            Mode::Release => branch(&mut code, &mut drops, 0x5d, 8, 9, 0),
            Mode::Overlay => unreachable!(),
        }
        let pass = code.len();
        if let Some(jump) = to_plain {
            jump_to(&mut code, jump, plain);
        }
        if let Some(jump) = to_pass {
            jump_to(&mut code, jump, pass);
        }
        if matches!(mode, Mode::Release) {
            code.push(Instruction::new(0x62, 6, 0, MARK, 0)); // clear mark after release
        }
    }
    code.extend([
        Instruction::new(0xb7, 0, 0, 0, 0),
        Instruction::new(0x95, 0, 0, 0, 0),
    ]);
    let drop = code.len();
    code.extend(deny());
    for jump in drops {
        jump_to(&mut code, jump, drop);
    }
    code
}

#[cfg(all(test, target_os = "linux", feature = "linux-wire-tests"))]
pub(super) fn fixture_admit(mode: Mode, state: i32, relay: i32, hook: &str) -> Vec<Instruction> {
    let mutation = std::env::var("MESH_FIXTURE_MUTATION");
    if mutation.as_deref() == Ok("relay-deadline") && hook == "to-outside" {
        assert!(matches!(mode, Mode::Release));
        return admission_program(mode, state, relay, false);
    }
    let mut code = admit(mode, state, relay);
    fixture_mutation(&mut code, hook, mutation.as_deref().unwrap_or_default());
    code
}

#[cfg(all(test, target_os = "linux", feature = "linux-wire-tests"))]
fn fixture_mutation(code: &mut [Instruction], hook: &str, mutation: &str) {
    let opcode = match mutation {
        "revision" => 0xad,
        "deadline" if hook == "to-outside" => 0x3d,
        "egress" if matches!(hook, "overlay-out" | "from-inside" | "to-outside") => 0x3d,
        "generation" if hook == "to-outside" => {
            let compare = Instruction::new(0x5d, 8, 9, 0, 0);
            let guard = code
                .iter_mut()
                .find(|insn| insn.code == compare.code && insn.registers == compare.registers)
                .unwrap();
            *guard = Instruction::new(0x05, 0, 0, 0, 0);
            return;
        }
        _ => return,
    };
    // The first deadline branch guards the whole mesh state. Leave the local
    // relay permit comparisons intact.
    let guard = code.iter_mut().find(|insn| insn.code == opcode).unwrap();
    *guard = Instruction::new(0x05, 0, 0, 0, 0);
}

#[cfg(all(test, target_os = "linux", feature = "linux-wire-tests"))]
pub(super) fn fixture_pass() -> Vec<Instruction> {
    let mut code = deny();
    code[0].immediate = 0;
    code
}

fn lookup(code: &mut Vec<Instruction>, fd: i32) {
    code.extend([
        Instruction::new(0x18, 1, 1, 0, fd), // pseudo map fd, ldimm64
        Instruction::new(0, 0, 0, 0, 0),
        Instruction::new(0xbf, 2, 10, 0, 0),
        Instruction::new(0x07, 2, 0, 0, -4),
        Instruction::new(0x85, 0, 0, 0, 1), // map_lookup_elem()
    ]);
}

fn branch(
    code: &mut Vec<Instruction>,
    jumps: &mut Vec<usize>,
    op: u8,
    dst: u8,
    src: u8,
    value: i32,
) {
    jumps.push(code.len());
    code.push(Instruction::new(op, dst, src, 0, value));
}

fn jump_to(code: &mut [Instruction], from: usize, to: usize) {
    code[from].offset = (to - from - 1) as i16;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_program_jumps_and_abi_are_stable() {
        assert_eq!(std::mem::size_of::<Instruction>(), 8);
        assert_eq!((INGRESS, EGRESS), (46, 47));
        for mode in [
            Mode::Overlay,
            Mode::Tag {
                accepts_relay: false,
            },
            Mode::Tag {
                accepts_relay: true,
            },
            Mode::Release,
        ] {
            let code = admit(mode, 11, 12);
            assert_eq!(code[1].immediate, 125);
            for (index, instruction) in code.iter().enumerate() {
                if instruction.offset > 0 && instruction.code & 7 == 5 {
                    let target = index + instruction.offset as usize + 1;
                    assert!(target < code.len());
                    assert_ne!(code[target].code, 0);
                }
            }
            assert_eq!(code[code.len() - 2].immediate, 2);
        }
    }

    #[test]
    fn relay_expiry_mutation_has_no_unreachable_instructions() {
        let code = admission_program(Mode::Release, 11, 12, false);
        let mut reached = vec![false; code.len()];
        reached[0] = true;
        for (index, instruction) in code.iter().enumerate() {
            assert!(reached[index], "unreachable instruction {index}");
            if instruction.code == 0x95 {
                continue;
            }
            if instruction.code & 7 == 5 && instruction.code != 0x85 {
                reached[index + 1 + instruction.offset as usize] = true;
            }
            if instruction.code != 0x05 {
                reached[index + 1] = true;
                if instruction.code == 0x18 {
                    reached[index + 2] = true;
                }
            }
        }
        let valid = [100, 8, 8, 4, 4, 17];
        assert_eq!(
            interpret_code(&code, 99, valid, RELAY_MARK | 1, None),
            (0, 0)
        );
        assert_eq!(interpret_code(&code, 100, valid, RELAY_MARK | 1, None).0, 2);
        assert_eq!(interpret_code(&code, 99, valid, 16, None).0, 2);
    }

    #[test]
    fn paused_renewal_cannot_revive_a_queued_packet_of_an_expired_grant() {
        use crate::{AppliedRevision, Gate};
        use std::time::Duration;

        let tick = Duration::from_nanos;
        let stamp = AppliedRevision {
            epoch: 8,
            revision: 4,
        };
        let previous = Gate {
            epoch: 8,
            required_revision: 4,
            deadline: tick(100),
        };
        let next = Gate {
            deadline: tick(200),
            ..previous
        };
        // The daemon's own sample (99) says the renewal is continuous.
        assert!(super::super::wire::live_renewal(
            tick(99),
            Some(stamp),
            previous,
            next
        ));

        let old = [100, 8, 8, 4, 4, 17];
        let (_, queued_mark) = interpret(
            Mode::Tag {
                accepts_relay: true,
            },
            99,
            old,
            0,
            None,
        );
        assert_eq!(queued_mark, 17);
        assert_eq!(interpret(Mode::Release, 101, old, queued_mark, None).0, 2);

        // Hazard: publishing the extension at 101 under the same generation
        // would release the datagram queued before the grant ran out.
        let revived = [200, 8, 8, 4, 4, 17];
        assert_eq!(
            interpret(Mode::Release, 101, revived, queued_mark, None).0,
            0
        );

        // The kernel commit reads its own clock at 101 and refuses.
        let mut map = Some(state_bytes(old));
        let frame = renewal_frame(&state_bytes(old), &state_bytes(revived));
        assert_eq!(
            run_renewal(101, &mut map, &frame).0,
            u64::from(RENEW_EXPIRED)
        );
        assert_eq!(map, Some(state_bytes(old)));
        assert_eq!(interpret(Mode::Release, 101, old, queued_mark, None).0, 2);

        // The refusal sends the adapter to fresh admission, which advances
        // the generation before reopening.
        let advanced = [200, 8, 8, 4, 4, 18];
        assert_eq!(
            interpret(Mode::Release, 101, advanced, queued_mark, None).0,
            2
        );
    }

    #[test]
    fn renewal_commit_checks_kernel_clock_and_expected_state_before_update() {
        let current = [100, 8, 8, 4, 4, 17];
        let next = [200, 8, 8, 4, 5, 17];
        let frame = renewal_frame(&state_bytes(current), &state_bytes(next));
        let verdict = |now: u64, map: Option<[u64; 6]>| {
            let mut map = map.map(state_bytes);
            let (status, trace) = run_renewal(now, &mut map, &frame);
            (status, map, trace)
        };

        // In time: one update, and the clock is the last helper before it.
        let (status, map, trace) = verdict(99, Some(current));
        assert_eq!(status, u64::from(RENEW_COMMITTED));
        assert_eq!(map, Some(state_bytes(next)));
        assert_eq!(trace, [26, 1, 125, 2]);

        // Deadline equality already drops, so it also refuses renewal.
        for now in [100, 101, u64::MAX] {
            let (status, map, trace) = verdict(now, Some(current));
            assert_eq!(status, u64::from(RENEW_EXPIRED), "now {now}");
            assert_eq!(map, Some(state_bytes(current)));
            assert_eq!(trace, [26, 1, 125]);
        }

        // A proposed deadline at or before the kernel clock is refused too.
        let short = renewal_frame(&state_bytes(current), &state_bytes([50, 8, 8, 4, 4, 17]));
        let mut map = Some(state_bytes(current));
        assert_eq!(
            run_renewal(60, &mut map, &short).0,
            u64::from(RENEW_EXPIRED)
        );
        assert_eq!(map, Some(state_bytes(current)));

        // Any change since the caller read the map, including a close that
        // advanced the generation, and a missing value refuse without update.
        for (index, changed) in [0, 1, 2, 3, 4, 5].map(|index| {
            let mut changed = current;
            changed[index] += 1;
            (index, changed)
        }) {
            let (status, map, trace) = verdict(99, Some(changed));
            assert_eq!(status, u64::from(RENEW_CHANGED), "word {index}");
            assert_eq!(map, Some(state_bytes(changed)));
            assert!(!trace.contains(&2));
        }
        let mut unstamped = state_bytes(current);
        unstamped[44..48].copy_from_slice(&0u32.to_ne_bytes());
        let mut map = Some(unstamped);
        assert_eq!(
            run_renewal(99, &mut map, &frame).0,
            u64::from(RENEW_CHANGED)
        );
        assert_eq!(map, Some(unstamped));
        assert_eq!(verdict(99, None).0, u64::from(RENEW_CHANGED));
    }

    fn state_bytes(words: [u64; 6]) -> [u8; STATE_LEN] {
        let mut bytes = [0; STATE_LEN];
        for (index, word) in words[..5].iter().enumerate() {
            bytes[index * 8..][..8].copy_from_slice(&word.to_ne_bytes());
        }
        bytes[40..44].copy_from_slice(&(words[5] as u32).to_ne_bytes());
        bytes[44..48].copy_from_slice(&1u32.to_ne_bytes());
        bytes
    }

    // Execute the renewal program with a byte-addressed stack and one map
    // value. Returns the verdict and the helper calls in order. Native CI
    // separately runs the real verifier and BPF_PROG_RUN.
    fn run_renewal(now: u64, map: &mut Option<[u8; STATE_LEN]>, frame: &[u8]) -> (u64, Vec<i32>) {
        const MAP: u64 = 11;
        const CONTEXT: u64 = 1;
        const VALUE: u64 = 1 << 20;
        const TOP: u64 = 1 << 24;
        const ENOENT: u64 = 2;
        let code = renew(MAP as i32);
        let mut stack = [0u8; 512];
        let slot = |address: u64, len: usize| {
            let offset = (address as usize)
                .checked_sub(TOP as usize - 512)
                .expect("stack access below frame");
            assert!(address + len as u64 <= TOP, "stack access above frame");
            offset..offset + len
        };
        let mut registers = [0u64; 11];
        registers[1] = CONTEXT;
        registers[10] = TOP;
        let mut trace = Vec::new();
        let mut pc = 0;
        while pc < code.len() {
            let insn = code[pc];
            let (dst, src) = if cfg!(target_endian = "little") {
                (insn.registers & 15, insn.registers >> 4)
            } else {
                (insn.registers >> 4, insn.registers & 15)
            };
            let (dst, src) = (usize::from(dst), usize::from(src));
            let immediate = insn.immediate as i64 as u64;
            let offset = insn.offset as i64 as u64;
            pc += 1;
            let jump = match insn.code {
                0x95 => return (registers[0], trace),
                0x85 => {
                    trace.push(insn.immediate);
                    let (r1, r2, r3, r4) = (registers[1], registers[2], registers[3], registers[4]);
                    registers[0] = match insn.immediate {
                        26 => {
                            assert_eq!(r1, CONTEXT);
                            let source = frame
                                .get(r2 as usize..(r2 + r4) as usize)
                                .expect("skb_load_bytes beyond the frame");
                            stack[slot(r3, r4 as usize)].copy_from_slice(source);
                            0
                        }
                        1 => {
                            assert_eq!(r1, MAP);
                            assert_eq!(stack[slot(r2, 4)], [0; 4]);
                            if map.is_some() {
                                VALUE
                            } else {
                                0
                            }
                        }
                        125 => now,
                        2 => {
                            assert_eq!((r1, r4), (MAP, 2), "update must require BPF_EXIST");
                            assert_eq!(stack[slot(r2, 4)], [0; 4]);
                            match map {
                                Some(value) => {
                                    value.copy_from_slice(&stack[slot(r3, STATE_LEN)]);
                                    0
                                }
                                None => ENOENT.wrapping_neg(),
                            }
                        }
                        helper => panic!("unexpected helper {helper}"),
                    };
                    // Calls clobber the caller-saved registers.
                    registers[1..6].fill(0xdead_beef);
                    false
                }
                0x18 | 0xb7 => {
                    registers[dst] = immediate;
                    pc += usize::from(insn.code == 0x18);
                    false
                }
                0xbf => {
                    registers[dst] = registers[src];
                    false
                }
                0x07 => {
                    registers[dst] = registers[dst].wrapping_add(immediate);
                    false
                }
                0x79 => {
                    let address = registers[src].wrapping_add(offset);
                    let bytes: [u8; 8] = if (VALUE..VALUE + STATE_LEN as u64).contains(&address) {
                        let start = (address - VALUE) as usize;
                        map.expect("load from a missing value")[start..start + 8]
                            .try_into()
                            .unwrap()
                    } else {
                        stack[slot(address, 8)].try_into().unwrap()
                    };
                    registers[dst] = u64::from_ne_bytes(bytes);
                    false
                }
                0x62 => {
                    let address = registers[dst].wrapping_add(offset);
                    stack[slot(address, 4)].copy_from_slice(&(immediate as u32).to_ne_bytes());
                    false
                }
                0x05 => true,
                0x15 => registers[dst] == immediate,
                0x55 => registers[dst] != immediate,
                0x3d => registers[dst] >= registers[src],
                0x5d => registers[dst] != registers[src],
                code => panic!("unexpected instruction {code:#x}"),
            };
            if jump {
                pc = (pc as i64 + i64::from(insn.offset)) as usize;
            }
        }
        panic!("no program verdict")
    }
    #[test]
    fn gate_program_checks_deadline_revision_epoch_generation_and_relay_permit() {
        let valid = [100, 8, 8, 4, 4, 17];
        let tag = Mode::Tag {
            accepts_relay: true,
        };
        assert_eq!(interpret(tag, 99, valid, 0, None), (0, 17));
        assert_eq!(interpret(Mode::Overlay, 100, valid, 0, None).0, 2);
        assert_eq!(interpret(Mode::Release, 99, valid, 17, None), (0, 0));
        assert_eq!(interpret(Mode::Release, 99, valid, 16, None).0, 2);
        let mut stale = valid;
        stale[2] = 7;
        assert_eq!(interpret(Mode::Release, 99, stale, 17, None).0, 2);
        stale = valid;
        stale[3] = 3;
        assert_eq!(interpret(tag, 99, stale, 0, None).0, 2);

        let relay = RELAY_MARK | 1;
        for mode in [tag, Mode::Release] {
            assert_eq!(interpret(mode, 99, valid, relay, None).0, 2);
            assert_eq!(interpret(mode, 99, valid, relay, Some((99, 17))).0, 2);
            assert_eq!(interpret(mode, 99, valid, relay, Some((100, 16))).0, 2);
            assert_eq!(interpret(mode, 99, valid, relay, Some((100, 17))).0, 0);
        }
    }

    // Execute the subset of eBPF used here with synthetic helper results.
    // Native CI separately exercises the kernel verifier and packet hooks.
    fn interpret(
        mode: Mode,
        now: u64,
        gate: [u64; 6],
        mark: u32,
        relay: Option<(u64, u64)>,
    ) -> (u64, u32) {
        interpret_code(&admit(mode, 11, 12), now, gate, mark, relay)
    }

    fn interpret_code(
        code: &[Instruction],
        now: u64,
        gate: [u64; 6],
        mut mark: u32,
        relay: Option<(u64, u64)>,
    ) -> (u64, u32) {
        let packet = 1;
        let gate_value = 2;
        let relay_value = 3;
        let mut registers = [0; 11];
        registers[1] = packet;
        let mut pc = 0;
        for _ in 0..code.len() {
            let insn = code[pc];
            let (dst, src) = if cfg!(target_endian = "little") {
                (insn.registers & 15, insn.registers >> 4)
            } else {
                (insn.registers >> 4, insn.registers & 15)
            };
            let dst = usize::from(dst);
            let src = usize::from(src);
            let immediate = insn.immediate as i64 as u64;
            pc += 1;
            let jump = match insn.code {
                0x95 => return (registers[0], mark),
                0x85 => {
                    registers[0] = match (insn.immediate, registers[1]) {
                        (125, _) => now,
                        (1, 11) => gate_value,
                        (1, 12) if relay.is_some() => relay_value,
                        (1, 12) => 0,
                        _ => panic!("unexpected helper"),
                    };
                    false
                }
                0x18 | 0xb7 => {
                    registers[dst] = immediate;
                    pc += usize::from(insn.code == 0x18);
                    false
                }
                0xbf => {
                    registers[dst] = registers[src];
                    false
                }
                0x07 => {
                    registers[dst] = registers[dst].wrapping_add(immediate);
                    false
                }
                0x61 | 0x79 => {
                    registers[dst] = match registers[src] {
                        value if value == gate_value => gate[insn.offset as usize / 8],
                        value if value == relay_value => {
                            let (deadline, generation) = relay.unwrap();
                            if insn.offset == 0 {
                                deadline
                            } else {
                                generation
                            }
                        }
                        value if value == packet => u64::from(mark),
                        _ => panic!("unexpected load"),
                    };
                    false
                }
                0x62 | 0x63 => {
                    if registers[dst] == packet {
                        mark = if insn.code == 0x62 {
                            immediate as u32
                        } else {
                            registers[src] as u32
                        };
                    }
                    false
                }
                0x05 => true,
                0x15 => registers[dst] == immediate,
                0x3d => registers[dst] >= registers[src],
                0x45 => registers[dst] & immediate != 0,
                0x5d => registers[dst] != registers[src],
                0xad => registers[dst] < registers[src],
                _ => panic!("unexpected instruction"),
            };
            if jump {
                pc += insn.offset as usize;
            }
        }
        panic!("no program verdict")
    }
}
