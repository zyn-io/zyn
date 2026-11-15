//! S10 for the machine and the loader: no input panics, and the same input
//! always gives the same machine. A deterministic generator, so a failure
//! reproduces from its seed.

use zyn_rv::{elf, reg, Control, Cpu, Fault, Host, Memory};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn word(&mut self) -> u32 {
        // Bias towards real opcodes so most words execute rather than fault.
        const OPS: [u32; 11] = [0x37, 0x17, 0x6f, 0x67, 0x63, 0x03, 0x23, 0x13, 0x33, 0x0f, 0x73];
        let w = self.next() as u32;
        if self.next() % 8 == 0 {
            w
        } else {
            (w & !0x7f) | OPS[(self.next() % OPS.len() as u64) as usize]
        }
    }
}

/// Continues on any ecall, charging what a7 asks (bounded): a host that
/// never halts, so runs end in faults or out of cycles.
struct Echo;
impl Host for Echo {
    fn ecall(&mut self, cpu: &mut Cpu) -> Result<Control, Fault> {
        cpu.charge((cpu.regs[reg::A7] % 1000) as u64)?;
        if cpu.regs[reg::A7] == 0 {
            return Ok(Control::Halt(cpu.regs[reg::A0]));
        }
        Ok(Control::Continue)
    }
}

fn run(code: &[u32], cycles: u64) -> (Result<u32, Fault>, Cpu) {
    let mut mem = Memory::new(64 * 1024).unwrap();
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    mem.write(0x1000, &bytes).unwrap();
    let mut cpu = Cpu::new(mem, 0x1000, cycles);
    // Registers pointing into memory, so loads and stores land as often as not.
    for (i, r) in cpu.regs.iter_mut().enumerate().skip(1) {
        *r = 0x1000 + (i as u32) * 0x700;
    }
    let r = cpu.run(&mut Echo);
    (r, cpu)
}

#[test]
fn random_programs_never_panic_and_always_end_the_same() {
    let mut rng = Rng(0x5eed_2026_1115);
    for _ in 0..4000 {
        let code: Vec<u32> = (0..64).map(|_| rng.word()).collect();
        let (a, ca) = run(&code, 20_000);
        let (b, cb) = run(&code, 20_000);
        assert_eq!(a, b);
        assert_eq!(ca, cb, "registers, memory and cycles agree");
        assert!(ca.cycles_used <= 20_000 + 1000);
    }
}

#[test]
fn hostile_elves_never_panic_the_loader() {
    let mut rng = Rng(0xe1f);
    let real = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../objectvm/tests/programs/counter.elf")).unwrap();
    assert!(elf::parse(&real, 1 << 20).is_ok());
    // Every prefix of a real one.
    for n in 0..real.len().min(4096) {
        let _ = elf::parse(&real[..n], 1 << 20);
    }
    // Random flips of a real one, and pure noise with a valid magic.
    for _ in 0..20_000 {
        let mut b = real.clone();
        for _ in 0..(1 + rng.next() % 6) {
            let i = (rng.next() as usize) % b.len().min(256);
            b[i] ^= 1 << (rng.next() % 8);
        }
        if let Ok(img) = elf::parse(&b, 1 << 20) {
            // Whatever loads must boot within its memory.
            assert!(img.end <= 1 << 20);
            let _ = zyn_rv::boot(&img, 1 << 20, 1000);
        }
        let mut noise: Vec<u8> = (0..(rng.next() % 400) as usize).map(|_| rng.next() as u8).collect();
        if noise.len() >= 4 {
            noise[..4].copy_from_slice(b"\x7fELF");
        }
        let _ = elf::parse(&noise, 1 << 20);
    }
}

/// Throughput of the interpreter, for setting cycle limits. Run with
/// `cargo test --release -p zyn-rv --test fuzz -- --ignored --nocapture`.
#[test]
#[ignore]
fn throughput() {
    // A tight loop of adds, a multiply, a load and a store, and a branch.
    let code = [
        0x0010_0293, // addi t0, zero, 1
        0x0000_0313, // addi t1, zero, 0
        0x0053_0333, // add t1, t1, t0
        0x0262_83b3, // mul t2, t0, t1
        0x0071_2023, // sw t2, 0(sp)  (sp set below)
        0x0001_2e03, // lw t3, 0(sp)
        0xfe00_08e3, // beq zero, zero, -16
    ];
    let mut mem = Memory::new(1 << 20).unwrap();
    let bytes: Vec<u8> = code.iter().flat_map(|w: &u32| w.to_le_bytes()).collect();
    mem.write(0x1000, &bytes).unwrap();
    let mut cpu = Cpu::new(mem, 0x1000, 50_000_000);
    cpu.regs[reg::SP] = 0x8000;
    let t = std::time::Instant::now();
    let r = cpu.run(&mut Echo);
    let s = t.elapsed().as_secs_f64();
    assert_eq!(r, Err(Fault::OutOfCycles));
    println!("{} instructions in {:.3} s: {:.0} M instructions/s", cpu.cycles_used, s, cpu.cycles_used as f64 / s / 1e6);
}

#[test]
fn offsets_near_the_top_of_the_address_space_are_refused() {
    let real = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../objectvm/tests/programs/counter.elf")).unwrap();
    let mut b = real.clone();
    b[28..32].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes()); // e_phoff
    assert!(elf::parse(&b, 1 << 20).is_err());
    let mut b = real;
    b[28..32].copy_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
    b[42..44].copy_from_slice(&0xFFFFu16.to_le_bytes()); // e_phentsize
    assert!(elf::parse(&b, 1 << 20).is_err());
}
