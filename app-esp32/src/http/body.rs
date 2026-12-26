use super::*;

pub(super) const BODY_DEADLINE: Duration = Duration::from_secs(30);

pub(crate) fn read_request_body<C: esp_idf_svc::http::server::Connection>(
    req: &mut esp_idf_svc::http::server::Request<C>,
    max_len: usize,
) -> Result<Vec<u8>, (u16, &'static str)> {
    let declared_len = req
        .header("Content-Length")
        .map(|value| value.parse::<usize>())
        .transpose()
        .map_err(|_| (400, "invalid Content-Length"))?;
    let started = Instant::now();
    crate::service_input::read_body(declared_len, max_len, |buf| {
        if started.elapsed() >= BODY_DEADLINE {
            return Err(());
        }
        req.read(buf).map_err(drop)
    })
}
