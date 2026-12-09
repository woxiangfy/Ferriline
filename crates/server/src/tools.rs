//! 内置自测工具：echo 服务与吞吐/并发基准（开发验收用，不影响服务端逻辑）。

use super::*;

pub(super) async fn echo_server(listen: &str) -> Result<()> {
    // 压测会在同一瞬间打进上万条连接；`TcpListener::bind` 的 1024 backlog 会直接 reset
    let addr: std::net::SocketAddr = listen
        .parse()
        .with_context(|| format!("地址非法: {listen}"))?;
    let socket = match addr {
        std::net::SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
        std::net::SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
    };
    socket
        .bind(addr)
        .with_context(|| format!("echo 绑定失败: {listen}"))?;
    let listener = socket.listen(16_384).context("echo listen 失败")?;
    println!("echo 已监听 {}", listener.local_addr()?);
    loop {
        let (socket, peer) = listener.accept().await.context("echo accept 失败")?;
        tokio::spawn(async move {
            socket.set_nodelay(true).ok();
            let (mut reader, mut writer) = socket.into_split();
            if let Err(err) = tokio::io::copy(&mut reader, &mut writer).await {
                tracing::debug!(%peer, error = %err, "echo 连接结束");
            }
        });
    }
}

/// 内置 UDP echo：收到的数据报原样发回
pub(super) async fn udp_echo_server(listen: &str) -> Result<()> {
    let socket = tokio::net::UdpSocket::bind(listen)
        .await
        .with_context(|| format!("UDP echo 绑定失败: {listen}"))?;
    println!("UDP echo 已监听 {}", socket.local_addr()?);
    let mut buf = vec![0u8; 65_507];
    loop {
        let (len, peer) = socket
            .recv_from(&mut buf)
            .await
            .context("UDP echo 接收失败")?;
        socket
            .send_to(&buf[..len], peer)
            .await
            .context("UDP echo 发送失败")?;
    }
}

/// 内置 UDP 收发+校验客户端：顺序发送带序号的包，按序号校验回包
pub(super) async fn udp_bench(
    addr: &str,
    count: usize,
    size: usize,
    sessions: usize,
) -> Result<()> {
    if count == 0 || sessions == 0 {
        bail!("--count 与 --sessions 必须大于 0");
    }
    if !(8..=65_507).contains(&size) {
        bail!("--size 必须在 8..=65507 之间（前 8 字节为序号）");
    }
    println!("目标 {addr}，会话 {sessions}，每会话 {count} 包，包长 {size}");
    let started = std::time::Instant::now();
    let mut tasks = Vec::with_capacity(sessions);
    for _ in 0..sessions {
        let addr = addr.to_string();
        tasks.push(tokio::spawn(async move {
            udp_bench_one(&addr, count, size).await
        }));
    }
    let mut received_total = 0usize;
    for task in tasks {
        received_total += task.await.context("UDP 压测任务异常退出")??;
    }
    let expected = count * sessions;
    let secs = started.elapsed().as_secs_f64().max(1e-9);
    println!(
        "完成：发送 {expected} 包，收到 {received_total} 包，丢失 {} 包，耗时 {secs:.2}s",
        expected - received_total
    );
    if received_total != expected {
        bail!("UDP 丢包 {} 个", expected - received_total);
    }
    Ok(())
}

/// 单个 UDP 会话：逐包发送并等待同序号回包
pub(super) async fn udp_bench_one(addr: &str, count: usize, size: usize) -> Result<usize> {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .context("绑定本地 UDP 端口失败")?;
    socket.connect(addr).await.context("UDP 目标不可达")?;
    let mut payload = vec![0u8; size];
    let mut buf = vec![0u8; size];
    let mut received = 0usize;
    for seq in 0..count {
        payload[..8].copy_from_slice(&(seq as u64).to_be_bytes());
        for (index, byte) in payload[8..].iter_mut().enumerate() {
            *byte = (seq as u8).wrapping_add(index as u8);
        }
        socket.send(&payload).await.context("UDP 发送失败")?;
        let waited = tokio::time::timeout(
            std::time::Duration::from_millis(2000),
            socket.recv(&mut buf),
        )
        .await;
        let Ok(Ok(len)) = waited else {
            continue;
        };
        if len != size {
            bail!("回包长度不符：期望 {size}，实际 {len}");
        }
        let got = u64::from_be_bytes(buf[..8].try_into().expect("8 字节"));
        if got != seq as u64 {
            bail!("回包序号错乱：期望 {seq}，实际 {got}");
        }
        if buf[..] != payload[..] {
            bail!("第 {seq} 包内容校验失败");
        }
        received += 1;
    }
    Ok(received)
}

/// 内置吞吐+校验客户端：并发发送可校验序列并核对回显字节
pub(super) async fn bench(addr: &str, bytes: u64, conns: usize, chunk: usize) -> Result<()> {
    if conns == 0 {
        bail!("--conns 必须大于 0");
    }
    if chunk == 0 {
        bail!("--chunk 必须大于 0");
    }
    println!("目标 {addr}，并发 {conns}，每连接 {bytes} 字节，块 {chunk} 字节");
    let started = std::time::Instant::now();
    let mut tasks = Vec::with_capacity(conns);
    for _ in 0..conns {
        let addr = addr.to_string();
        tasks.push(tokio::spawn(
            async move { bench_one(&addr, bytes, chunk).await },
        ));
    }
    let mut total = 0u64;
    for task in tasks {
        total += task.await.context("压测任务异常退出")??;
    }
    let secs = started.elapsed().as_secs_f64().max(1e-9);
    println!(
        "完成：{total} 字节，耗时 {secs:.2}s，平均 {:.1} MiB/s，校验一致",
        total as f64 / secs / 1024.0 / 1024.0
    );
    Ok(())
}

/// 单条连接：一边发一边收，发送结束半关闭写端后读到 EOF 为止
pub(super) async fn bench_one(addr: &str, bytes: u64, chunk: usize) -> Result<u64> {
    let socket = TcpStream::connect(addr)
        .await
        .with_context(|| format!("连接 {addr} 失败"))?;
    socket.set_nodelay(true).ok();
    // 关闭时直接 RST（SO_LINGER=0），不让压测端把临时端口留在 TIME_WAIT 里。
    // 本机压测是「bench → 服务端 → 客户端 → 目标」两跳，6000 并发要占用 12000 个
    // 临时端口；Windows 默认动态区间只有 16384 个，若每次压测结束都留下 6000 个
    // TIME_WAIT，紧接着的下一轮就会因为拿不到端口而把「连接被拒」误判成隧道故障。
    // 数据已全部读完并校验、半关闭也已确认，这里用 RST 收尾不影响结论。
    // tokio 把该方法标了 deprecated，理由是「SO_LINGER 会让 drop 阻塞线程」；
    // 那说的是非零超时，0 就是「立即 RST」，不会阻塞。
    #[allow(deprecated)]
    socket.set_linger(Some(Duration::ZERO)).ok();
    let (mut reader, mut writer) = socket.into_split();

    let sender = tokio::spawn(async move {
        let mut buf = vec![0u8; chunk];
        let mut sent = 0u64;
        while sent < bytes {
            let take = (bytes - sent).min(chunk as u64) as usize;
            for (offset, slot) in buf[..take].iter_mut().enumerate() {
                *slot = bench_pattern(sent + offset as u64);
            }
            writer.write_all(&buf[..take]).await.context("写入失败")?;
            sent += take as u64;
        }
        // 半关闭写端，让 echo 侧知道没有更多数据
        writer.shutdown().await.context("关闭写端失败")?;
        Ok::<u64, anyhow::Error>(sent)
    });

    let mut buf = vec![0u8; chunk];
    let mut got = 0u64;
    loop {
        let n = reader.read(&mut buf).await.context("读取失败")?;
        if n == 0 {
            break;
        }
        for (offset, byte) in buf[..n].iter().enumerate() {
            let pos = got + offset as u64;
            let expect = bench_pattern(pos);
            if *byte != expect {
                bail!("第 {pos} 字节校验失败：期望 {expect:#04x}，实际 {byte:#04x}");
            }
        }
        got += n as u64;
    }
    let sent = sender.await.context("发送任务异常退出")??;
    if got != bytes {
        bail!("回传字节数不符：期望 {bytes}，实际 {got}（发送 {sent}）");
    }
    Ok(got)
}

/// 位置相关的伪随机字节：错位、多传、少传都能立刻查出来
pub(super) fn bench_pattern(pos: u64) -> u8 {
    (pos.wrapping_mul(2_654_435_761) >> 24) as u8
}
