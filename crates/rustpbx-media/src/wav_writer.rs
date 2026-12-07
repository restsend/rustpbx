use anyhow::Result;
use audio_codec::CodecType;
use std::path::Path;
use tokio::fs::File;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter, SeekFrom};

const WAV_WRITE_BUF_BYTES: usize = 128 * 1024;

pub(crate) struct CodecWavWriter {
    file: BufWriter<File>,
    sample_rate: u32,
    channels: u16,
    codec: Option<CodecType>,
    written_bytes: u32,
}

impl CodecWavWriter {
    pub fn new(file: File, sample_rate: u32, channels: u16, codec: Option<CodecType>) -> Self {
        Self {
            file: BufWriter::with_capacity(WAV_WRITE_BUF_BYTES, file),
            sample_rate,
            channels,
            codec,
            written_bytes: 0,
        }
    }
    pub async fn create(
        path: &str,
        sample_rate: u32,
        channels: u16,
        codec: Option<CodecType>,
    ) -> Result<Self> {
        let file = match File::create(path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = Path::new(path).parent()
                    && !parent.as_os_str().is_empty()
                {
                    tokio::fs::create_dir_all(parent).await?;
                }
                File::create(path).await.map_err(|err| {
                    anyhow::anyhow!("Failed to create recorder file {path}: {err}")
                })?
            }
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "Failed to create recorder file {path}: {error}"
                ));
            }
        };
        let mut writer = Self::new(file, sample_rate, channels, codec);
        writer.write_header().await?;
        writer.file.flush().await?;
        Ok(writer)
    }

    async fn write_header(&mut self) -> Result<()> {
        let header = Self::wav_header(
            self.codec,
            self.sample_rate,
            self.channels,
            self.written_bytes,
        );
        self.file.write_all(&header).await?;
        Ok(())
    }

    pub async fn write_packet(&mut self, data: &[u8]) -> Result<()> {
        self.file.write_all(data).await?;
        self.written_bytes += data.len() as u32;
        Ok(())
    }

    /// Total WAV file size in bytes (44-byte RIFF header + encoded audio bytes).
    pub fn file_size(&self) -> u64 {
        44 + u64::from(self.written_bytes)
    }

    pub async fn finalize(&mut self) -> Result<()> {
        self.file.seek(SeekFrom::Start(0)).await?;
        self.write_header().await?;
        self.file.flush().await?;
        Ok(())
    }

    fn wav_header(
        codec: Option<CodecType>,
        sample_rate: u32,
        channels: u16,
        data_size: u32,
    ) -> [u8; 44] {
        rustpbx_record_common::wav_header(
            &rustpbx_record_common::WavSpec {
                codec,
                sample_rate,
                channels,
            },
            data_size,
        )
    }
}
