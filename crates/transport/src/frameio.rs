//! 控制帧的异步读写（基于 tokio 的 AsyncRead/AsyncWrite）。

use frl_proto::frame::{FrameHeader, HEADER_LEN};
use frl_proto::msg::MsgType;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::Error;

/// 按消息类型选择载荷上限后读一个控制帧
///
/// 只有 `ConfigSync` 允许 4 MiB（隧道多、白名单长），其余控制消息仍限 1 MiB。
pub async fn read_frame_auto<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(u8, u8, Vec<u8>), Error> {
    let mut raw = [0u8; HEADER_LEN];
    reader.read_exact(&mut raw).await?;
    let header = FrameHeader::decode(&raw)?;
    let len = header.checked_len(limit_for(header.msg_type))?;
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    Ok((header.msg_type, header.flags, payload))
}

/// 该消息类型的载荷上限
fn limit_for(msg_type: u8) -> usize {
    if msg_type == MsgType::ConfigSync.as_u8() {
        frl_proto::frame::MAX_CONFIG_PAYLOAD
    } else {
        frl_proto::frame::MAX_PAYLOAD
    }
}

/// 读一个控制帧，返回 `(type, flags, payload)`
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_payload: usize,
) -> Result<(u8, u8, Vec<u8>), Error> {
    let mut raw = [0u8; HEADER_LEN];
    reader.read_exact(&mut raw).await?;
    let header = FrameHeader::decode(&raw)?;
    let len = header.checked_len(max_payload)?;
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    Ok((header.msg_type, header.flags, payload))
}

/// 写一个控制帧（写侧同样按消息类型校验载荷上限，超限直接报错断开）
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg_type: MsgType,
    payload: &[u8],
) -> Result<(), Error> {
    let max = limit_for(msg_type.as_u8());
    if payload.len() > max {
        return Err(Error::Frame(frl_proto::frame::FrameError::PayloadTooLarge(
            payload.len() as u32,
        )));
    }
    let header = FrameHeader::new(msg_type, 0, payload.len());
    let mut buf = Vec::with_capacity(HEADER_LEN + payload.len());
    buf.extend_from_slice(&header.encode());
    buf.extend_from_slice(payload);
    writer.write_all(&buf).await?;
    writer.flush().await?;
    Ok(())
}

/// 序列化并写一个控制消息
pub async fn write_msg<W: AsyncWrite + Unpin, M: Serialize>(
    writer: &mut W,
    msg_type: MsgType,
    msg: &M,
) -> Result<(), Error> {
    let payload = serde_json::to_vec(msg)?;
    write_frame(writer, msg_type, &payload).await
}

/// 解析控制消息载荷
pub fn parse_msg<M: DeserializeOwned>(payload: &[u8]) -> Result<M, Error> {
    Ok(serde_json::from_slice(payload)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use frl_proto::msg::Ping;

    #[tokio::test]
    async fn frame_roundtrip_over_duplex() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let ping = Ping { ts: 123 };
        write_msg(&mut client, MsgType::Ping, &ping).await.unwrap();

        let (ty, flags, payload) = read_frame(&mut server, frl_proto::frame::MAX_PAYLOAD)
            .await
            .unwrap();
        assert_eq!(ty, MsgType::Ping.as_u8());
        assert_eq!(flags, 0);
        let back: Ping = parse_msg(&payload).unwrap();
        assert_eq!(back.ts, 123);
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected() {
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        // 声明的长度超过上限，读端应立即报错而不去分配内存
        let header = FrameHeader::new(MsgType::ConfigSync, 0, 0);
        let mut raw = header.encode();
        raw[2..].copy_from_slice(&(frl_proto::frame::MAX_PAYLOAD as u32 + 1).to_be_bytes());
        writer.write_all(&raw).await.unwrap();

        let err = read_frame(&mut reader, frl_proto::frame::MAX_PAYLOAD)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Frame(_)));
    }

    #[tokio::test]
    async fn config_sync_allows_payload_above_default_limit() {
        // ConfigSync 走 4 MiB 上限：隧道多、白名单长时配置会超过普通帧的 1 MiB
        let (mut writer, mut reader) = tokio::io::duplex(8 * 1024);
        let payload_len = frl_proto::frame::MAX_PAYLOAD + 16;
        let sender = tokio::spawn(async move {
            let payload = vec![7u8; payload_len];
            write_frame(&mut writer, MsgType::ConfigSync, &payload)
                .await
                .unwrap();
        });
        let (ty, _, payload) = read_frame_auto(&mut reader).await.unwrap();
        assert_eq!(ty, MsgType::ConfigSync.as_u8());
        assert_eq!(payload.len(), payload_len);
        sender.await.unwrap();
    }

    #[tokio::test]
    async fn config_sync_above_its_own_limit_is_rejected() {
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        let header = FrameHeader::new(MsgType::ConfigSync, 0, 0);
        let mut raw = header.encode();
        raw[2..].copy_from_slice(&(frl_proto::frame::MAX_CONFIG_PAYLOAD as u32 + 1).to_be_bytes());
        writer.write_all(&raw).await.unwrap();

        let err = read_frame_auto(&mut reader).await.unwrap_err();
        assert!(matches!(err, Error::Frame(_)));
    }

    #[tokio::test]
    async fn write_side_rejects_payload_above_limit() {
        let (mut writer, _reader) = tokio::io::duplex(1024);
        let payload = vec![0u8; frl_proto::frame::MAX_PAYLOAD + 1];
        let err = write_frame(&mut writer, MsgType::CommandResult, &payload)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Frame(_)));
        // ConfigSync 仍允许 4 MiB 上限内的更大载荷（这里只验校验口径，不真的分配 4 MiB）
        let err = write_frame(
            &mut writer,
            MsgType::ConfigSync,
            &vec![0u8; frl_proto::frame::MAX_CONFIG_PAYLOAD + 1],
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Error::Frame(_)));
    }
}
