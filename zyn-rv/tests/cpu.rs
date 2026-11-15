//! The machine against the ISA: every rv32im instruction, the results the
//! spec defines for division by zero and overflow, faults, and metering.

use zyn_rv::{reg, Control, Cpu, Fault, Host, Memory, GUARD};

// A tiny assembler: enough encodings to write the tests by hand.
fn r(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}
fn i(imm: i32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}
fn s(imm: i32, rs2: u32, rs1: u32, f3: u32) -> u32 {
    let imm = imm as u32;
    ((imm >> 5 & 0x7f) << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | ((imm & 31) << 7) | 0x23
}
fn b(imm: i32, rs2: u32, rs1: u32, f3: u32) -> u32 {
    let imm = imm as u32;
    ((imm >> 12 & 1) << 31) | ((imm >> 5 & 0x3f) << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | ((imm >> 1 & 0xf) << 8) | ((imm >> 11 & 1) << 7) | 0x63
}
fn u(imm: u32, rd: u32, op: u32) -> u32 {
    (imm & 0xffff_f000) | (rd << 7) | op
}
fn j(imm: i32, rd: u32) -> u32 {
    let imm = imm as u32;
    ((imm >> 20 & 1) << 31) | ((imm >> 1 & 0x3ff) << 21) | ((imm >> 11 & 1) << 20) | ((imm >> 12 & 0xff) << 12) | (rd << 7) | 0x6f
}
fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    i(imm, rs1, 0, rd, 0x13)
}
fn li(rd: u32, v: u32) -> Vec<u32> {
    // lui + addi with the usual carry correction.
    let lo = ((v & 0xfff) as i32) << 20 >> 20;
    let hi = v.wrapping_sub(lo as u32);
    vec![u(hi, rd, 0x37), addi(rd, rd, lo)]
}
const ECALL: u32 = 0x73;
const EBREAK: u32 = 0x0010_0073;

/// Halts with a0 on `ecall` 0; counts other calls.
struct Halter {
    calls: u32,
}
impl Host for Halter {
    fn ecall(&mut self, cpu: &mut Cpu) -> Result<Control, Fault> {
        self.calls += 1;
        match cpu.regs[reg::A7] {
            0 => Ok(Control::Halt(cpu.regs[reg::A0])),
            1 => {
                cpu.charge(10)?;
                Ok(Control::Continue)
            }
            n => Err(Fault::Host(n)),
        }
    }
}

const BASE: u32 = 0x1000;

fn machine(code: &[u32]) -> Cpu {
    let mut mem = Memory::new(64 * 1024).unwrap();
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    mem.write(BASE, &bytes).unwrap();
    Cpu::new(mem, BASE, 1_000_000)
}

/// Run `code` then halt, returning the registers.
fn run(mut code: Vec<u32>) -> Cpu {
    code.push(addi(17, 0, 0)); // a7 = 0
    code.push(ECALL);
    let mut cpu = machine(&code);
    cpu.run(&mut Halter { calls: 0 }).expect("runs");
    cpu
}

/// `op a, b` for an R-type with a in x5 and b in x6, result in x7.
fn rop(f7: u32, f3: u32, a: u32, bv: u32) -> u32 {
    let mut code = li(5, a);
    code.extend(li(6, bv));
    code.push(r(f7, 6, 5, f3, 7, 0x33));
    run(code).regs[7]
}

#[test]
fn arithmetic_and_logic() {
    assert_eq!(rop(0, 0, 7, 5), 12);
    assert_eq!(rop(0, 0, u32::MAX, 1), 0, "add wraps");
    assert_eq!(rop(0x20, 0, 5, 7), (-2i32) as u32);
    assert_eq!(rop(0, 1, 1, 33), 2, "sll takes the low five bits");
    assert_eq!(rop(0, 2, (-1i32) as u32, 0), 1, "slt is signed");
    assert_eq!(rop(0, 3, (-1i32) as u32, 0), 0, "sltu is unsigned");
    assert_eq!(rop(0, 4, 0b1100, 0b1010), 0b0110);
    assert_eq!(rop(0, 5, 0x8000_0000, 31), 1);
    assert_eq!(rop(0x20, 5, 0x8000_0000, 31), u32::MAX, "sra keeps the sign");
    assert_eq!(rop(0, 6, 0b1100, 0b1010), 0b1110);
    assert_eq!(rop(0, 7, 0b1100, 0b1010), 0b1000);
}

#[test]
fn multiply_and_divide_as_the_isa_defines() {
    let m = |f3, a: i64, b: i64| rop(1, f3, a as u32, b as u32);
    assert_eq!(m(0, 7, -3), (-21i32) as u32);
    assert_eq!(m(1, -1, -1), 0, "mulh");
    assert_eq!(m(1, i32::MIN as i64, i32::MIN as i64), 0x4000_0000);
    assert_eq!(m(2, -1, u32::MAX as i64), u32::MAX, "mulhsu: -1 × (2³²-1)");
    assert_eq!(m(3, u32::MAX as i64, u32::MAX as i64), 0xffff_fffe, "mulhu");
    assert_eq!(m(4, -7, 2), (-3i32) as u32, "div rounds toward zero");
    assert_eq!(m(4, 5, 0), u32::MAX, "div by zero is -1");
    assert_eq!(m(4, i32::MIN as i64, -1), i32::MIN as u32, "div overflow is the dividend");
    assert_eq!(m(5, 5, 0), u32::MAX, "divu by zero is all ones");
    assert_eq!(m(6, -7, 2), (-1i32) as u32, "rem takes the dividend's sign");
    assert_eq!(m(6, 5, 0), 5, "rem by zero is the dividend");
    assert_eq!(m(6, i32::MIN as i64, -1), 0, "rem overflow is zero");
    assert_eq!(m(7, 5, 0), 5, "remu by zero is the dividend");
    assert_eq!(m(7, 7, 3), 1);
}

#[test]
fn immediates_shifts_and_x0() {
    let mut code = li(5, 0x8000_0001);
    code.push(i(-1, 5, 0, 6, 0x13)); // addi x6 = x5 - 1
    code.push(i(0x01f, 5, 5, 7, 0x13)); // srli x7 = x5 >> 31
    code.push(i(0x41f, 5, 5, 8, 0x13)); // srai x8 = x5 >>a 31
    code.push(i(4, 5, 1, 9, 0x13)); // slli x9 = x5 << 4
    code.push(i(-1, 5, 2, 10 + 18, 0x13)); // slti x28 = x5 < -1 (signed): true
    code.push(i(-1, 5, 3, 29, 0x13)); // sltiu x29 = x5 < 0xffffffff: true
    code.push(addi(0, 0, 55)); // writes to x0 vanish
    let c = run(code);
    assert_eq!(c.regs[6], 0x8000_0000);
    assert_eq!(c.regs[7], 1);
    assert_eq!(c.regs[8], u32::MAX);
    assert_eq!(c.regs[9], 0x10);
    assert_eq!(c.regs[28], 1);
    assert_eq!(c.regs[29], 1);
    assert_eq!(c.regs[0], 0);
}

#[test]
fn loads_and_stores_sign_extend_and_tolerate_misalignment() {
    let mut code = li(5, 0x2000);
    code.extend(li(6, 0x8081_82f3));
    code.push(s(0, 6, 5, 2)); // sw
    code.push(s(9, 6, 5, 2)); // sw at +9: misaligned
    code.push(i(0, 5, 0, 7, 0x03)); // lb
    code.push(i(0, 5, 4, 8, 0x03)); // lbu
    code.push(i(2, 5, 1, 9, 0x03)); // lh at +2
    code.push(i(2, 5, 5, 28, 0x03)); // lhu at +2
    code.push(i(9, 5, 2, 29, 0x03)); // lw at +9
    code.push(s(-1, 6, 5, 0)); // sb at 0x1fff: still mapped
    let c = run(code);
    assert_eq!(c.regs[7], 0xffff_fff3);
    assert_eq!(c.regs[8], 0xf3);
    assert_eq!(c.regs[9], 0xffff_8081);
    assert_eq!(c.regs[28], 0x8081);
    assert_eq!(c.regs[29], 0x8081_82f3);
    assert_eq!(c.mem.slice(0x1fff, 1).unwrap(), &[0xf3]);
}

#[test]
fn branches_and_jumps() {
    // Count x5 down from 5, adding to x6, with a backward bne.
    let mut code = vec![addi(5, 0, 5), addi(6, 0, 0)];
    code.push(r(0, 5, 6, 0, 6, 0x33)); // add x6 += x5
    code.push(addi(5, 5, -1));
    code.push(b(-8, 0, 5, 1)); // bne x5, x0, -8
    // blt / bge / bltu / bgeu
    code.push(addi(7, 0, -1));
    code.push(b(8, 0, 7, 4)); // blt -1 < 0: skip next
    code.push(addi(28, 0, 1)); // skipped
    code.push(b(8, 0, 7, 7)); // bgeu 0xffffffff >= 0: skip next
    code.push(addi(29, 0, 1)); // skipped
    // jal over one instruction, link in x30; jalr back is tested via auipc.
    code.push(j(8, 30));
    code.push(addi(31, 0, 1)); // skipped
    code.push(u(0x1000, 31, 0x17)); // auipc x31 = pc + 0x1000
    let c = run(code);
    assert_eq!(c.regs[6], 15);
    assert_eq!(c.regs[28], 0);
    assert_eq!(c.regs[29], 0);
    assert_eq!(c.regs[30], BASE + 4 * 11);
    assert_eq!(c.regs[31], BASE + 4 * 12 + 0x1000);
}

#[test]
fn jalr_clears_the_low_bit() {
    // x5 = address of the halt sequence + 1; jalr there.
    let code = vec![u(0, 5, 0x17), addi(5, 5, 17), i(0, 5, 0, 1, 0x67), addi(6, 0, 9), addi(17, 0, 0), ECALL];
    let mut cpu = machine(&code);
    cpu.run(&mut Halter { calls: 0 }).unwrap();
    assert_eq!(cpu.regs[6], 0, "the addi at +12 was jumped over");
    assert_eq!(cpu.regs[1], BASE + 12);
}

#[test]
fn faults_are_values() {
    let fault = |code: Vec<u32>| machine(&code).run(&mut Halter { calls: 0 }).unwrap_err();
    assert_eq!(fault(vec![i(0, 0, 2, 5, 0x03)]), Fault::Memory { addr: 0 }, "null load");
    let mut low = li(5, GUARD - 1);
    low.push(i(0, 5, 0, 6, 0x03));
    assert_eq!(fault(low), Fault::Memory { addr: GUARD - 1 }, "the byte below the guard");
    let mut far = li(5, 0x10000 - 2);
    far.push(i(0, 5, 2, 6, 0x03)); // lw straddling the end
    assert_eq!(fault(far), Fault::Memory { addr: 0x10000 - 2 });
    assert_eq!(fault(vec![0x0000_0053]), Fault::Illegal { pc: BASE, word: 0x53 }, "fadd.s: no F");
    assert_eq!(fault(vec![0x3000_2573]), Fault::Illegal { pc: BASE, word: 0x3000_2573 }, "csrr: no CSRs");
    assert_eq!(fault(vec![0x1000_a02f]), Fault::Illegal { pc: BASE, word: 0x1000_a02f }, "lr.w: no A");
    assert_eq!(fault(vec![EBREAK]), Fault::Breakpoint { pc: BASE });
    assert_eq!(fault(vec![0]), Fault::Illegal { pc: BASE, word: 0 });
    assert_eq!(fault(vec![addi(17, 0, 5), ECALL]), Fault::Host(5));
    // A jump to an odd word address, and off the end of memory.
    assert_eq!(fault(vec![addi(5, 0, 0x102), i(0, 5, 0, 0, 0x67)]), Fault::Fetch { pc: 0x102 });
    let mut off = li(5, 0x20000);
    off.push(i(0, 5, 0, 0, 0x67));
    assert_eq!(fault(off), Fault::Fetch { pc: 0x20000 });
}

#[test]
fn cycles_are_counted_and_bounded() {
    // An infinite loop runs out at exactly the budget.
    let mut cpu = machine(&[j(0, 0)]);
    cpu.cycles_left = 1000;
    assert_eq!(cpu.run(&mut Halter { calls: 0 }), Err(Fault::OutOfCycles));
    assert_eq!(cpu.cycles_used, 1000);

    // Three instructions, one host call charging 10, then the halting ecall.
    let mut cpu = machine(&[addi(10, 0, 1), addi(17, 0, 1), ECALL, addi(17, 0, 0), ECALL]);
    let mut h = Halter { calls: 0 };
    assert_eq!(cpu.run(&mut h), Ok(1));
    assert_eq!(cpu.cycles_used, 5 + 10);
    assert_eq!(h.calls, 2);

    // A host charge it cannot afford faults and leaves the budget empty.
    let mut cpu = machine(&[addi(17, 0, 1), ECALL]);
    cpu.cycles_left = 5;
    assert_eq!(cpu.run(&mut Halter { calls: 0 }), Err(Fault::OutOfCycles));
    assert_eq!(cpu.cycles_left, 0);
}

#[test]
fn the_same_program_gives_the_same_machine() {
    let mut code = li(5, 0xdead_beef);
    code.extend(li(6, 12345));
    code.push(r(1, 6, 5, 4, 7, 0x33));
    code.push(s(-4, 7, 2, 2)); // sw at sp-4: the top word of memory
    let a = machine(&code);
    let mut x = a.clone();
    let mut y = a;
    let rx = x.run(&mut Halter { calls: 0 });
    let ry = y.run(&mut Halter { calls: 0 });
    assert_eq!(rx, ry);
    assert_eq!(x, y);
}
