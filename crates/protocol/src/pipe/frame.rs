use crate::{MAX_FRAME, VERSION};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Serialize, Deserialize)]
struct Packet<T> {
    version: u16,
    body: T,
}

pub(super) async fn read<T: DeserializeOwned>(p: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let len = p.read_u32_le().await? as usize;
    ensure!(len > 0 && len <= MAX_FRAME, "Invalid control frame size");
    let mut data = vec![0; len];
    p.read_exact(&mut data).await?;
    let packet: Packet<T> = serde_json::from_slice(&data)?;
    ensure!(packet.version == VERSION, "Unsupported protocol version");
    Ok(packet.body)
}

fn encode(body: impl Serialize) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&Packet {
        version: VERSION,
        body,
    })
}

pub(super) async fn write(p: &mut (impl AsyncWrite + Unpin), body: impl Serialize) -> Result<()> {
    write_frame(p, &encode(body)?).await
}

pub(super) async fn reply(
    p: &mut (impl AsyncWrite + Unpin),
    body: &Result<Value, String>,
) -> Result<()> {
    let data = encode(body)?;
    if data.len() > MAX_FRAME {
        return write(
            p,
            Err::<Value, _>("Engine response exceeds the control frame limit"),
        )
        .await;
    }
    write_frame(p, &data).await
}

async fn write_frame(p: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> Result<()> {
    ensure!(
        data.len() <= MAX_FRAME,
        "Response too large; request a smaller page"
    );
    p.write_u32_le(data.len() as u32).await?;
    p.write_all(data).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::runtime::Builder;

    #[test]
    fn rejects_invalid_frame_without_waiting_for_payload() {
        let rt = Builder::new_current_thread().build().unwrap();
        for n in [0u32, MAX_FRAME as u32 + 1] {
            let bytes = n.to_le_bytes();
            let err = rt
                .block_on(read::<Value>(&mut bytes.as_slice()))
                .unwrap_err();
            assert_eq!(err.to_string(), "Invalid control frame size");
        }
        let mut bytes = Vec::new();
        rt.block_on(write(&mut bytes, true)).unwrap();
        assert!(
            rt.block_on(read::<bool>(&mut &bytes[..bytes.len() - 1]))
                .is_err()
        );
        assert!(rt.block_on(read::<bool>(&mut bytes.as_slice())).unwrap());
    }

    #[test]
    fn oversized_replies_are_one_bounded_error_frame() {
        let rt = Builder::new_current_thread().build().unwrap();
        let overhead = encode(Ok::<_, String>("")).unwrap().len();
        let exact = Ok(Value::String("x".repeat(MAX_FRAME - overhead)));
        let mut bytes = Vec::new();
        rt.block_on(reply(&mut bytes, &exact)).unwrap();
        assert_eq!(bytes.len(), MAX_FRAME + 4);
        assert_eq!(
            rt.block_on(read::<Result<Value, String>>(&mut bytes.as_slice()))
                .unwrap(),
            exact
        );
        for body in [
            Ok(Value::String("x".repeat(MAX_FRAME + 1 - overhead))),
            Err("private window name".repeat(MAX_FRAME / 10)),
        ] {
            bytes.clear();
            rt.block_on(reply(&mut bytes, &body)).unwrap();
            let mut input = bytes.as_slice();
            let result = rt
                .block_on(read::<Result<Value, String>>(&mut input))
                .unwrap();
            assert_eq!(
                result.unwrap_err(),
                "Engine response exceeds the control frame limit"
            );
            assert!(input.is_empty());
        }
    }

    #[test]
    fn oversized_request_writes_no_bytes() {
        let rt = Builder::new_current_thread().build().unwrap();
        let mut bytes = Vec::new();
        let command = crate::Command::Detail {
            id: "x".repeat(MAX_FRAME),
        };
        assert!(rt.block_on(write(&mut bytes, &command)).is_err());
        assert!(bytes.is_empty());
    }
}
