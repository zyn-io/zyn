//! Ask a zyn-lightd for compact blocks and summarise them.
use std::net::TcpStream;
use zyn_custody::lightd::{decode, read_frame, request, unwrap_reply, write_frame};
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (addr, from, count) = (&a[1], a[2].parse::<u64>().unwrap(), a[3].parse::<u32>().unwrap());
    let mut s = TcpStream::connect(addr).unwrap();
    write_frame(&mut s, &request::blocks(from, count)).unwrap();
    let r = read_frame(&mut s, 64 << 20).unwrap();
    match unwrap_reply(&r).map_err(|e| format!("{e:?}")).and_then(|body| decode::blocks(&body).map_err(|e| format!("{e:?}"))) {
        Ok(blocks) => for b in blocks {
            let hash: String = b.hash.iter().rev().map(|x| format!("{x:02x}")).collect();
            println!("{} {} txs={} orchard={} ironwood={}", b.height, &hash[..16], b.txs.len(),
                b.txs.iter().map(|t| t.orchard.len()).sum::<usize>(), b.txs.iter().map(|t| t.ironwood.len()).sum::<usize>());
        },
        Err(e) => println!("error: {e}"),
    }
}
