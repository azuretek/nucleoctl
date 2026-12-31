//! `nucleoctl connect`: a QR code a Núcleo app scans to pair with the gateway.
//!
//! The code is the gateway's own pairing setup code, minted by `device.pair.setupCode` with the `control-ui`
//! profile through the gateway's CLI inside the container: the gateway's address and a bootstrap token that pairs
//! one Control UI device once, expires within minutes, and carries no admin or pairing access. It never holds the
//! gateway's token, and nucleoctl never reads the token to make it. The code reaches nucleoctl on the CLI's standard
//! output and goes to the terminal only; it is in no command line, file or log.

use anyhow::{Context, bail};
use serde::Deserialize;

use crate::install::cli;
use crate::runtime::{RunOutput, Runtime};

/// The gateway RPC that mints a pairing code, and the profile that makes it a Núcleo app code.
const METHOD: &str = "device.pair.setupCode";
const PROFILE: &str = "control-ui";

/// What the gateway answers, the parts nucleoctl uses.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Code {
    pub setup_code: String,
    pub expires_at_ms: u64,
    pub gateway_url: String,
    #[serde(default)]
    pub access: Option<String>,
}

/// The RPC's parameters: the Núcleo app profile, no PNG (the terminal draws its own), and the address the phone
/// reaches when one is given.
pub fn params(url: Option<&str>) -> serde_json::Value {
    let mut params = serde_json::json!({ "bootstrapProfile": PROFILE, "includeQr": false });
    if let Some(url) = url {
        params["publicUrl"] = serde_json::Value::String(url.to_string());
    }
    params
}

/// The gateway CLI call inside the container. It asks for admin access because minting a pairing code is an admin
/// method; the CLI signs in with the gateway's own config, so no credential is passed.
pub fn command(url: Option<&str>) -> Vec<String> {
    let params = params(url).to_string();
    cli(&["gateway", "call", METHOD, "--admin", "--json", "--params", &params])
}

/// Reads the CLI's answer, or says why there is no code in words that name the fix.
pub fn read_answer(run: &RunOutput, url_given: bool) -> anyhow::Result<Code> {
    if run.code != 0 {
        let said = if run.stderr.trim().is_empty() { run.stdout.trim() } else { run.stderr.trim() };
        if said.contains("bootstrapProfile") || said.contains("must be equal to one of the allowed values") {
            bail!(
                "this gateway cannot make a Núcleo app pairing code yet; update it to a release that can \
                 (nucleoctl update --apply), or approve the app's device from the Control UI's Devices page"
            );
        }
        if !url_given && (said.contains("loopback") || said.contains("Gateway URL unavailable")) {
            bail!(
                "the gateway does not know an address a phone can reach; pass the one you use, such as \
                 --url https://gateway.example.ts.net (see Remote access in the README)"
            );
        }
        bail!("the gateway refused to make a pairing code (exit {}): {said}", run.code);
    }
    let code: Code = serde_json::from_str(run.stdout.trim()).context("reading the gateway's pairing code")?;
    if code.setup_code.is_empty() {
        bail!("the gateway answered without a pairing code");
    }
    if code.access.as_deref().is_some_and(|a| a != PROFILE) {
        bail!("this gateway made a pairing code of another kind; update it to a release with Núcleo app pairing codes");
    }
    Ok(code)
}

/// The QR code as terminal text: two module rows per line, light modules drawn as blocks and dark ones left as the
/// terminal's background, with a quiet zone around it. Drawn this way it scans on the dark background most
/// terminals use, the same way the gateway's own `openclaw qr` draws.
pub fn render_qr(text: &str) -> anyhow::Result<String> {
    let qr = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::M).context("making the QR code")?;
    let width = qr.width();
    let colors = qr.to_colors();
    const QUIET: usize = 2;
    let size = width + 2 * QUIET;
    let light = |x: usize, y: usize| -> bool {
        if x < QUIET || y < QUIET || x >= QUIET + width || y >= QUIET + width {
            return true;
        }
        colors[(y - QUIET) * width + (x - QUIET)] == qrcode::Color::Light
    };
    let mut out = String::new();
    for y in (0..size).step_by(2) {
        for x in 0..size {
            let top = light(x, y);
            let bottom = y + 1 >= size || light(x, y + 1);
            out.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push('\n');
    }
    Ok(out)
}

/// Whole minutes from now until `expires_at_ms`, at least one while the code is still good.
fn minutes_left(expires_at_ms: u64, now_ms: u64) -> u64 {
    expires_at_ms.saturating_sub(now_ms).div_ceil(60_000)
}

/// The screen `connect` prints.
pub fn render(code: &Code, now_ms: u64) -> anyhow::Result<String> {
    let minutes = minutes_left(code.expires_at_ms, now_ms);
    let unit = if minutes == 1 { "minute" } else { "minutes" };
    Ok(format!(
        "Scan this with the Núcleo app to pair it with {url}:\n\n{qr}\n\
         It pairs one device, once, and expires in {minutes} {unit}. It holds no gateway token, and the device it \
         pairs can chat and answer approvals but not change settings.\n\n\
         On a computer, paste this code into the Núcleo app instead:\n{setup}\n",
        url = code.gateway_url,
        qr = render_qr(&code.setup_code)?,
        setup = code.setup_code,
    ))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Asks the gateway for a pairing code and prints it.
pub async fn run<R: Runtime>(runtime: &R, container: &str, url: Option<&str>) -> anyhow::Result<()> {
    if let Some(url) = url {
        check_url(url)?;
    }
    let answer = runtime.exec(container, &command(url), &[]).await?;
    let code = read_answer(&answer, url.is_some())?;
    print!("{}", render(&code, now_ms())?);
    Ok(())
}

/// The address a phone reaches: an https or wss origin, or http and ws for a gateway on this machine or a LAN.
pub fn check_url(url: &str) -> anyhow::Result<()> {
    let scheme = url.split_once("://").map(|(s, _)| s.to_ascii_lowercase());
    match scheme.as_deref() {
        Some("https" | "wss" | "http" | "ws") if url.len() > url.find("://").unwrap_or(0) + 3 => Ok(()),
        _ => bail!("{url:?} is not an address a phone can reach; give one such as https://gateway.example.ts.net"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(code: i64, stdout: &str, stderr: &str) -> RunOutput {
        RunOutput { code, stdout: stdout.into(), stderr: stderr.into() }
    }

    #[test]
    fn asks_the_gateway_for_a_nucleo_app_code_and_passes_no_credential() {
        let cmd = command(Some("https://gateway.example.ts.net"));
        assert_eq!(&cmd[..6], ["node", "dist/index.js", "gateway", "call", "device.pair.setupCode", "--admin"]);
        let sent: serde_json::Value = serde_json::from_str(cmd.last().unwrap()).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({
                "bootstrapProfile": "control-ui",
                "includeQr": false,
                "publicUrl": "https://gateway.example.ts.net",
            })
        );
        assert!(!cmd.iter().any(|a| a.contains("token") || a.contains("password")), "{cmd:?}");
        assert!(params(None).get("publicUrl").is_none());
    }

    #[test]
    fn reads_the_code_the_gateway_answers() {
        let code = read_answer(
            &run(
                0,
                r#"{"setupId":"s1","expiresAtMs":1700000600000,"setupCode":"eyJ1cmwiOiJ3c3M6Ly9nIn0","gatewayUrl":"wss://g.example","auth":"token","urlSource":"request.publicUrl","access":"control-ui"}"#,
                "",
            ),
            true,
        )
        .unwrap();
        assert_eq!(code.setup_code, "eyJ1cmwiOiJ3c3M6Ly9nIn0");
        assert_eq!(code.expires_at_ms, 1_700_000_600_000);
        assert_eq!(code.gateway_url, "wss://g.example");
    }

    #[test]
    fn names_the_fix_when_the_gateway_cannot_make_one() {
        let old = read_answer(
            &run(1, "", "Gateway call failed: invalid device.pair.setupCode params: at /bootstrapProfile: must be equal to one of the allowed values"),
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(old.contains("update it"), "{old}");
        let loopback = read_answer(
            &run(1, "", "Gateway call failed: Gateway is only bound to loopback. Set gateway.bind=lan"),
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(loopback.contains("--url"), "{loopback}");
        // A code of another kind is refused rather than shown as a Núcleo app code.
        let other = read_answer(
            &run(0, r#"{"setupCode":"x","expiresAtMs":1,"gatewayUrl":"wss://g","access":"full"}"#, ""),
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(other.contains("another kind"), "{other}");
    }

    /// Turns the terminal drawing back into pixels and decodes it, so the test proves what a camera reads.
    fn decode(drawn: &str) -> String {
        let rows: Vec<Vec<char>> = drawn.lines().map(|l| l.chars().collect()).collect();
        let width = rows[0].len();
        let height = rows.len() * 2;
        let scale = 4;
        let pixel = |x: usize, y: usize| -> u8 {
            let (mx, my) = (x / scale, y / scale);
            let c = rows[my / 2][mx];
            let light = matches!((c, my % 2), ('█', _) | ('▀', 0) | ('▄', 1));
            // Drawn light-on-dark, so a light module is the code's light colour.
            if light { 255 } else { 0 }
        };
        let mut img = rqrr::PreparedImage::prepare_from_greyscale(width * scale, height * scale, pixel);
        let grids = img.detect_grids();
        assert_eq!(grids.len(), 1, "one QR code in the drawing");
        grids[0].decode().unwrap().1
    }

    #[test]
    fn the_terminal_drawing_decodes_to_the_exact_code() {
        let setup = "eyJ1cmwiOiJ3c3M6Ly9nYXRld2F5LmV4YW1wbGUudHMubmV0IiwiYm9vdHN0cmFwVG9rZW4iOiJhYmMxMjMiLCJleHBpcmVzQXRNcyI6MTcwMDAwMDYwMDAwMH0";
        assert_eq!(decode(&render_qr(setup).unwrap()), setup);
    }

    #[test]
    fn the_screen_says_once_and_when_it_expires_and_holds_no_token() {
        let code = Code {
            setup_code: "eyJ1cmwiOiJ3c3M6Ly9nIn0".into(),
            expires_at_ms: 600_000,
            gateway_url: "wss://g.example".into(),
            access: Some("control-ui".into()),
        };
        let screen = render(&code, 0).unwrap();
        assert!(screen.contains("once, and expires in 10 minutes"), "{screen}");
        assert!(screen.contains("wss://g.example"));
        assert!(screen.ends_with("eyJ1cmwiOiJ3c3M6Ly9nIn0\n"));
        assert_eq!(minutes_left(600_000, 599_999), 1);
        assert_eq!(minutes_left(600_000, 700_000), 0);
    }

    #[test]
    fn takes_an_address_a_phone_can_reach() {
        for url in ["https://g.example.ts.net", "wss://g.example", "http://192.168.1.5:18789", "ws://g.local"] {
            check_url(url).unwrap();
        }
        for url in ["g.example", "ftp://g", "https://", ""] {
            assert!(check_url(url).is_err(), "{url}");
        }
    }
}
