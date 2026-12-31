//! The commands for PEQ bands, crossovers and FIR filters.

use crate::{Cli, CrossoverCommand, FirCommand, PeqCommand};
use minidsp::client::MiniDspClient;
use minidsp_protocol::biquad::{self, BYPASS};
use minidsp_protocol::device::dsp::{CrossoverGroup, FirFilter, PeqBand};
use std::io::Cursor;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn chosen(index: &str, count: usize, what: &str) -> Result<Vec<usize>> {
    if index.eq_ignore_ascii_case("all") {
        return Ok((0..count).collect());
    }
    let number = index
        .parse()
        .map_err(|_| format!("invalid {what} '{index}' (expected number or 'all')"))?;
    if number >= count {
        return Err(format!("{what} {number} out of range").into());
    }
    Ok(vec![number])
}

fn runnable(filters: &[[f32; 5]]) -> Result {
    match filters.iter().find_map(biquad::refusal) {
        Some(reason) => Err(reason.into()),
        None => Ok(()),
    }
}

/// The filters in a file, or an error before anything is written.
fn read_filters(file: &str) -> Result<Vec<[f32; 5]>> {
    let filters = biquad::parse(&std::fs::read_to_string(file)?)?;
    if filters.is_empty() {
        return Err(format!("no filters in {file}").into());
    }
    Ok(filters)
}

/// Write the next filter of a file to every slot, given as its name and
/// address, and clear the slots that are left over.
async fn import(client: &MiniDspClient, slots: &[(String, u16)], file: &str) -> Result {
    let filters = read_filters(file)?;
    for (number, (name, addr)) in slots.iter().enumerate() {
        let filter = filters.get(number);
        client
            .write_biquad(*addr, filter.unwrap_or(&BYPASS))
            .await?;
        match filter {
            Some(_) => println!("{name}: Applied imported filter: biquad{}", number + 1),
            None => println!("{name}: Cleared filter"),
        }
    }
    if filters.len() > slots.len() {
        eprintln!(
            "Warning: Some filters were not imported because they didn't fit (try using `all`)"
        );
    }
    Ok(())
}

pub async fn peq(
    client: &MiniDspClient,
    bands: &[PeqBand],
    index: &str,
    command: &PeqCommand,
) -> Result {
    let slots: Vec<_> = chosen(index, bands.len(), "PEQ band")?
        .into_iter()
        .map(|number| (format!("PEQ {number}"), bands[number].addr))
        .collect();
    match *command {
        PeqCommand::Set { b0, b1, b2, a1, a2 } => {
            for (_, addr) in slots {
                client.write_biquad(addr, &[b0, b1, b2, a1, a2]).await?;
            }
            return Ok(());
        }
        PeqCommand::Bypass { state } => {
            for (_, addr) in slots {
                client.bypass_filter(addr, state).await?;
            }
            return Ok(());
        }
        PeqCommand::Clear => {
            for (_, addr) in &slots {
                client.write_biquad(*addr, &BYPASS).await?;
            }
        }
        PeqCommand::Import { ref file, .. } => import(client, &slots, file).await?,
    }
    for (_, addr) in slots {
        client.bypass_filter(addr, false).await?;
    }
    Ok(())
}

/// The low pass and high pass of an output. With bass management it has two
/// more groups, for that, which `all` leaves alone as in minidsp-rs.
const OWN_GROUPS: usize = 2;

/// minidsp-rs's `crossover <group> <index> <command>`.
fn crossover_command(args: &[String]) -> Result<(&str, &str, PeqCommand)> {
    use clap::Parser;
    let [group, index, command @ ..] = args else {
        return Err("expected crossover <group> <index> <set|bypass|clear|import>".into());
    };
    let prefix = ["minidsp", "output", "0", "peq", "0"].map(str::to_owned);
    match Cli::try_parse_from(prefix.iter().chain(command))?.command {
        Some(crate::Command::Output {
            cmd: crate::ChannelCommand::Peq { cmd, .. },
            ..
        }) => Ok((group, index, cmd)),
        _ => Err("invalid crossover command".into()),
    }
}

pub async fn crossover(
    client: &MiniDspClient,
    groups: &[CrossoverGroup],
    command: &CrossoverCommand,
) -> Result {
    let args = match command {
        CrossoverCommand::Compatibility(args) => args,
        CrossoverCommand::Set {
            group,
            coefficients,
        } => {
            let named = groups.get(usize::from(*group));
            let named = named.ok_or_else(|| format!("crossover group {group} out of range"))?;
            let (filters, rest) = coefficients.as_chunks::<5>();
            if filters.len() != usize::from(named.filters) || !rest.is_empty() {
                let expected = 5 * named.filters;
                return Err(
                    format!("crossover group {group} takes {expected} coefficients").into(),
                );
            }
            runnable(filters)?;
            for (addr, coeffs) in named.biquads().zip(filters) {
                client.write_biquad(addr, coeffs).await?;
            }
            return Ok(());
        }
        CrossoverCommand::Bypass { state } => {
            for group in groups.iter().take(OWN_GROUPS) {
                client.bypass_filter(group.addr, *state).await?;
            }
            return Ok(());
        }
    };
    let (group, index, command) = crossover_command(args)?;
    let mut numbers = chosen(group, groups.len(), "crossover group")?;
    numbers.truncate(OWN_GROUPS);
    let slots = |index: &str| -> Result<Vec<(String, u16)>> {
        let mut slots = Vec::new();
        for &number in &numbers {
            let filters: Vec<u16> = groups[number].biquads().collect();
            for index in chosen(index, filters.len(), "crossover filter")? {
                slots.push((format!("Xover {number}.{index}"), filters[index]));
            }
        }
        Ok(slots)
    };
    let named = slots(index)?;
    match command {
        PeqCommand::Set { b0, b1, b2, a1, a2 } => {
            for (_, addr) in named {
                client.write_biquad(addr, &[b0, b1, b2, a1, a2]).await?;
            }
            return Ok(());
        }
        PeqCommand::Bypass { state } => {
            for &number in &numbers {
                client.bypass_filter(groups[number].addr, state).await?;
            }
            return Ok(());
        }
        PeqCommand::Clear => {
            for (_, addr) in slots("all")? {
                client.write_biquad(addr, &BYPASS).await?;
            }
            return Ok(());
        }
        PeqCommand::Import { file, .. } => import(client, &named, &file).await?,
    }
    for &number in &numbers {
        client.bypass_filter(groups[number].addr, false).await?;
    }
    Ok(())
}

pub async fn fir(client: &MiniDspClient, fir: FirFilter, command: &FirCommand) -> Result {
    let taps = match command {
        FirCommand::Bypass { state } => {
            client.set_status_bypass(fir.bypass, *state).await?;
            return Ok(());
        }
        FirCommand::Set { taps } => taps.clone(),
        FirCommand::Clear => Vec::new(),
        FirCommand::Load { file } | FirCommand::Import { file, .. } => {
            let taps = read_taps(&std::fs::read(file)?, client.profile().sample_rate)?;
            if taps.is_empty() {
                return Err(format!("no coefficients in {file}").into());
            }
            taps
        }
    };
    client.load_fir_coefficients(fir, &taps).await?;
    Ok(())
}

/// FIR coefficients from a mono WAV file, or from text with one on each line.
fn read_taps(contents: &[u8], rate: u32) -> Result<Vec<f32>> {
    if !contents.starts_with(b"RIFF") {
        return std::str::from_utf8(contents)?
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| Ok(line.parse()?))
            .collect();
    }
    let mut wav = hound::WavReader::new(Cursor::new(contents))?;
    let spec = wav.spec();
    if spec.sample_rate != rate {
        return Err(format!(
            "the WAV file has {} samples a second and the device {rate}",
            spec.sample_rate
        )
        .into());
    }
    if spec.channels != 1 {
        return Err("the WAV file must be mono".into());
    }
    Ok(match spec.sample_format {
        hound::SampleFormat::Float => wav.samples().collect::<hound::Result<_>>()?,
        hound::SampleFormat::Int => {
            let full_scale = 2f32.powi(i32::from(spec.bits_per_sample) - 1);
            wav.samples::<i32>()
                .map(|sample| Ok(sample? as f32 / full_scale))
                .collect::<hound::Result<_>>()?
        }
    })
}

#[cfg(test)]
#[path = "../../minidsp/tests/support/fake_hd.rs"]
mod fake_hd;

#[cfg(test)]
mod tests {
    use super::fake_hd::{FakeHd, Memory};
    use super::*;
    use minidsp_protocol::commands;
    use minidsp_protocol::device::dsp::OutputChannel;
    use minidsp_protocol::dialect::Dialect;
    use minidsp_protocol::snapshot::{
        UNFINISHED_COPY_TOKEN, UNFINISHED_RESET_TOKEN, UNFINISHED_SAVE_TOKEN,
    };
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Semaphore;

    const FIRST: [f32; 5] = [0.999, -1.99, 0.992, 1.99, -0.991];
    const SECOND: [f32; 5] = [1.01, -1.95, 0.95, 1.95, -0.96];

    struct Bench {
        client: MiniDspClient,
        memory: Arc<Mutex<Memory>>,
    }

    impl Bench {
        async fn new() -> Self {
            Self::of(None).await
        }

        async fn of(model: Option<(u8, u8)>) -> Self {
            let memory = Arc::new(Mutex::new(Memory::default()));
            memory.lock().unwrap().model = model;
            let acks = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS));
            let client = MiniDspClient::connect(FakeHd::connect(&memory, &acks)).await;
            Self {
                client: client.unwrap(),
                memory,
            }
        }

        /// The filter writes one line of a command file causes.
        async fn filters_written(&self, line: &str) -> Result<Vec<Vec<u8>>> {
            self.memory.lock().unwrap().sent.clear();
            let result = crate::cli::execute_line(&self.client, line, None).await;
            let mut sent = std::mem::take(&mut self.memory.lock().unwrap().sent);
            sent.retain(|payload| {
                matches!(
                    payload[0],
                    commands::CMD_WRITE_BIQUAD | commands::CMD_BYPASS_FILTER
                )
            });
            assert!(result.is_ok() || sent.is_empty(), "{line}: {sent:02x?}");
            result.map(|()| sent)
        }

        fn output(&self, index: usize) -> OutputChannel {
            self.client.profile().dsp_table.unwrap().outputs[index]
        }

        fn loaded_fir(&self, output: usize) -> Vec<f32> {
            let fir = self.output(output).fir.unwrap();
            let memory = self.memory.lock().unwrap();
            let taps = u32::from_le_bytes(memory.ram[&fir.taps_count]) as u16;
            (fir.data_start..fir.data_start + taps)
                .map(|addr| f32::from_le_bytes(memory.ram[&addr]))
                .collect()
        }
    }

    fn filter(addr: u16, coeffs: &[f32; 5]) -> Vec<u8> {
        commands::write_biquad(addr, coeffs, &Dialect::NEW)
    }

    fn bypass(addr: u16, bypass: bool) -> Vec<u8> {
        commands::bypass_filter(addr, bypass, &Dialect::NEW)
    }

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str, contents: impl AsRef<[u8]>) -> Self {
            let name = format!("minidsp-open-{}-{name}", std::process::id());
            let path = std::env::temp_dir().join(name);
            std::fs::write(&path, contents).unwrap();
            Self(path)
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn rew_export(filters: &[[f32; 5]]) -> String {
        let export = |(number, [b0, b1, b2, a1, a2]): (usize, &[f32; 5])| {
            format!("biquad{number},\nb0={b0},\nb1={b1},\nb2={b2},\na1={a1},\na2={a2},\n")
        };
        (1..).zip(filters).map(export).collect()
    }

    #[tokio::test]
    async fn filter_commands_write_what_minidsp_rs_writes() {
        let bench = Bench::new().await;
        let band = 8360;
        let crossover = bench.output(1).crossover;
        let &[low, high] = crossover else {
            panic!("a 2x4 HD has two crossover groups");
        };
        let [low, high] = [low.addr, high.addr];
        for (line, wanted) in [
            (
                "input 1 peq 3 set -- 0.999 -1.99 0.992 1.99 -0.991",
                vec![filter(band, &FIRST)],
            ),
            (
                "input 1 peq 3 clear",
                vec![filter(band, &BYPASS), bypass(band, false)],
            ),
            (
                "output 1 crossover 1 2 set -- 0.999 -1.99 0.992 1.99 -0.991",
                vec![filter(high + 10, &FIRST)],
            ),
            (
                "output 1 crossover all 0 bypass on",
                vec![bypass(low, true), bypass(high, true)],
            ),
            (
                "output 1 crossover 0 0 clear",
                [0, 5, 10, 15]
                    .map(|offset| filter(low + offset, &BYPASS))
                    .into(),
            ),
        ] {
            assert_eq!(bench.filters_written(line).await.unwrap(), wanted, "{line}");
        }
        for refused in [
            "input 1 peq 10 clear",
            "output 1 crossover 2 0 clear",
            "output 1 crossover 0 4 clear",
            "input 1 peq all set -- 0.999 -1.99 0.992 -1.99 0.991",
        ] {
            assert!(bench.filters_written(refused).await.is_err(), "{refused}");
        }
    }

    #[tokio::test]
    async fn an_original_ezbeq_can_clear_a_film_on_a_flex_htx() {
        let bench = Bench::of(Some((32, 115))).await;
        for line in ["input 3 mute off", "input 3 gain -- 0.00"] {
            let result = crate::cli::execute_line(&bench.client, line, None).await;
            result.unwrap_or_else(|error| panic!("{line}: {error}"));
        }
        let memory = bench.memory.lock().unwrap();
        assert_eq!(memory.stored[&0][&43], [2, 0, 0, 0]);
        assert_eq!(memory.stored[&0][&51], 0f32.to_le_bytes());
    }

    /// The command has a MiniDSP on USB to itself, so nobody else would do it.
    #[tokio::test(start_paused = true)]
    async fn what_broke_off_blocks_no_command_for_good() {
        let gain = Bench::new().await.output(0).gain;
        let stored = |bench: &Bench, preset| bench.memory.lock().unwrap().stored[&preset][&gain];
        let quieter = "output 0 gain -- -6";
        const SILENT_START: [u8; 4] = [0; 4];
        for (preset, marked, token) in [
            (0, 0..1, UNFINISHED_RESET_TOKEN),
            (2, 1..4, UNFINISHED_COPY_TOKEN),
            (0, 0..1, UNFINISHED_SAVE_TOKEN),
            (2, 0..0, SILENT_START),
        ] {
            let bench = Bench::new().await;
            let run = async |line: &str| crate::cli::execute_line(&bench.client, line, None).await;
            if token == SILENT_START {
                run("debug send 060101").await.unwrap();
                bench.memory.lock().unwrap().restart();
            }
            for at in marked.map(|preset| preset * 4) {
                let mut memory = bench.memory.lock().unwrap();
                memory.tokens[at..at + 4].copy_from_slice(&token);
            }
            if token == UNFINISHED_SAVE_TOKEN {
                let refused = run(quieter).await.unwrap_err().to_string();
                assert!(refused.contains("save it again"), "{refused}");
                run("debug send 04ffc801020304").await.unwrap();
            }
            run(&format!("config {preset}")).await.unwrap();
            run(quieter).await.unwrap();
            assert_eq!(
                stored(&bench, preset),
                (-6f32).to_le_bytes(),
                "{token:02x?}"
            );
        }
    }

    #[tokio::test]
    async fn every_crossover_group_does_not_include_bass_management() {
        let bench = Bench::of(Some((32, 115))).await;
        let &[low, high, bass, _] = bench.output(5).crossover else {
            panic!("a Flex HTx has four crossover groups");
        };
        let [low, high, bass] = [low.addr, high.addr, bass.addr];
        for (command, wanted) in [
            (
                "output 5 crossover all all bypass on",
                vec![bypass(low, true), bypass(high, true)],
            ),
            (
                "output 5 crossover 2 all bypass on",
                vec![bypass(bass, true)],
            ),
        ] {
            assert_eq!(bench.filters_written(command).await.unwrap(), wanted);
        }
    }

    #[tokio::test]
    async fn filters_are_imported_from_a_rew_export() {
        let bench = Bench::new().await;
        let output = bench.output(0);
        let high = output.crossover[1].addr;
        let export = TempFile::new("export.txt", rew_export(&[FIRST, SECOND]));
        let import = |target: &str| format!("output 0 {target} import '{}'", export.0.display());

        let bands: Vec<u16> = output.peq.iter().map(|band| band.addr).collect();
        let mut every = vec![filter(bands[0], &FIRST), filter(bands[1], &SECOND)];
        every.extend(bands[2..].iter().map(|&addr| filter(addr, &BYPASS)));
        every.extend(bands.iter().map(|&addr| bypass(addr, false)));
        for (target, wanted) in [
            ("peq all", every),
            (
                "peq 4",
                vec![filter(bands[4], &FIRST), bypass(bands[4], false)],
            ),
            (
                "crossover 1 all",
                vec![
                    filter(high, &FIRST),
                    filter(high + 5, &SECOND),
                    filter(high + 10, &BYPASS),
                    filter(high + 15, &BYPASS),
                    bypass(high, false),
                ],
            ),
        ] {
            let written = bench.filters_written(&import(target)).await.unwrap();
            assert_eq!(written, wanted, "{target}");
        }

        let [b0, b1, b2, a1, a2] = SECOND;
        for contents in [rew_export(&[FIRST, [b0, b1, b2, -a1, -a2]]), String::new()] {
            std::fs::write(&export.0, contents).unwrap();
            assert!(bench.filters_written(&import("peq all")).await.is_err());
        }
    }

    #[tokio::test]
    async fn fir_filters_come_from_arguments_text_or_wav_files() {
        let bench = Bench::new().await;
        let run = async |line: String| crate::cli::execute_line(&bench.client, &line, None).await;
        run("output 2 fir set -- 0.9 0.05 -0.02".into())
            .await
            .unwrap();
        assert_eq!(bench.loaded_fir(2), [0.9, 0.05, -0.02, 0.0, 0.0, 0.0]);
        run("output 2 fir clear".into()).await.unwrap();
        assert_eq!(bench.loaded_fir(2), [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);

        let load = |file: &TempFile| format!("output 2 fir import '{}'", file.0.display());
        let text = TempFile::new("taps.txt", "# taps\n0.5\n\n-0.125\n");
        run(load(&text)).await.unwrap();
        assert_eq!(bench.loaded_fir(2)[..2], [0.5, -0.125]);

        let wav = |rate, bits, format, taps: &[f32]| {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: rate,
                bits_per_sample: bits,
                sample_format: format,
            };
            let mut contents = Cursor::new(Vec::new());
            let mut writer = hound::WavWriter::new(&mut contents, spec).unwrap();
            for &tap in taps {
                match format {
                    hound::SampleFormat::Float => writer.write_sample(tap),
                    hound::SampleFormat::Int => writer.write_sample((tap * 32768.0) as i32),
                }
                .unwrap();
            }
            writer.finalize().unwrap();
            contents.into_inner()
        };
        let (float, int) = (hound::SampleFormat::Float, hound::SampleFormat::Int);
        let file = TempFile::new("taps.wav", wav(96_000, 32, float, &[0.75, 1.5]));
        run(load(&file)).await.unwrap();
        assert_eq!(bench.loaded_fir(2)[..2], [0.75, 1.5]);
        std::fs::write(&file.0, wav(96_000, 16, int, &[0.25, -1.0])).unwrap();
        run(load(&file)).await.unwrap();
        assert_eq!(bench.loaded_fir(2)[..2], [0.25, -1.0]);

        std::fs::write(&file.0, wav(48_000, 16, int, &[0.5])).unwrap();
        assert!(run(load(&file)).await.is_err());
        assert_eq!(bench.loaded_fir(2)[..2], [0.25, -1.0]);
    }
}
