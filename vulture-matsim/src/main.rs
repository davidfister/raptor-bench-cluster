//! gRPC routing server. Mirrors RoutingServerPH (startup, thread pool,
//! shutdown) and RoutingServicePH (request handling, profiling CSV).

mod matsim;

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use matsim::{MatsimTimetable, PlanElement};
use tokio::sync::{Notify, oneshot};
use tonic::{Request, Response, Status, transport::Server};
use vulture::{RaptorCache, Timetable};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// Generated from the same routing.proto the Java server uses.
pub mod routing {
    tonic::include_proto!("routing");
}

use routing::routing_service_server::{RoutingService, RoutingServiceServer};

/// Java listens on 50051; bench-rust.sh expects the Rust server on 50052.
const PORT: u16 = 50052;
const NANO_SEC_PER_SEC: u64 = 1_000_000_000;

// The files berlin-v6.4-10pct.config.xml points to (with --localFiles they sit
// next to the config). Paths are relative to vulture-matsim/.
const DEFAULT_SCHEDULE: &str = "../external/config/berlin-v6.4-transitSchedule.xml.gz";
const DEFAULT_NETWORK: &str = "../external/config/berlin-v6.4-network-with-pt.xml.gz";

// ------------------------------------------------------------
// Command line (RoutingServerPH options)
// ------------------------------------------------------------

struct Args {
    threads: usize,
    output: String,
    schedule: String,
    network: String,
    profile: bool,
}

fn parse_args() -> Args {
    let mut args = Args {
        threads: 1,
        output: "output".to_string(),
        schedule: DEFAULT_SCHEDULE.to_string(),
        network: DEFAULT_NETWORK.to_string(),
        profile: true,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().unwrap_or_else(|| panic!("{arg} needs a value"));
        match arg.as_str() {
            "--threads" => args.threads = value().parse().expect("--threads needs a number"),
            "--output" => args.output = value(),
            "--schedule" => args.schedule = value(),
            "--network" => args.network = value(),
            "--no-profile" => args.profile = false,
            // `make run ARGS=<cpus>` from bench-rust.sh passes a bare number
            n if n.parse::<usize>().is_ok() => args.threads = n.parse().unwrap(),
            other => panic!("unknown argument: {other}"),
        }
    }
    args
}

// ------------------------------------------------------------
// Service (RoutingServicePH)
// ------------------------------------------------------------

#[derive(Clone)]
struct ProfilingEntry {
    thread: usize,
    now: i64,
    departure_time: i64,
    from: String,
    to: String,
    start: u128,
    duration: u128,
    travel_time: i64,
    request_id: Vec<u8>,
}

type Job = (routing::Request, oneshot::Sender<routing::Response>);

struct RoutingServicePH {
    jobs: flume::Sender<Job>,
    profiling_entries: Arc<Vec<Mutex<Vec<ProfilingEntry>>>>, // one list per router thread
    output: String,
    profile: bool,
    shutdown: Arc<Notify>,
    dummy: bool, //to test if client is the bottleneck
}

#[tonic::async_trait]
impl RoutingService for RoutingServicePH {
    /// Like Java's executor: the request is handled entirely on a router thread.
    async fn get_route(&self, request: Request<routing::Request>) -> Result<Response<routing::Response>, Status> {
    	if self.dummy {
		    let request_id = request.into_inner().request_id;
		    return Ok(Response::new(routing::Response { legs: vec![], activities: vec![], request_id }));
        }
        let (reply, response) = oneshot::channel();
        self.jobs
            .send((request.into_inner(), reply))
            .map_err(|_| Status::unavailable("router threads are gone"))?;
        let response = response
            .await
            .map_err(|_| Status::internal("router thread dropped the request"))?;
        Ok(Response::new(response))
    }

    async fn shutdown(&self, _: Request<()>) -> Result<Response<()>, Status> {
        println!("Received shutdown request");
        self.write_profiling_entries();

        println!("Shutting down routing service");
        self.shutdown.notify_one();
        Ok(Response::new(()))
    }
}

impl RoutingServicePH {
    fn write_profiling_entries(&self) {
        if !self.profile {
            return;
        }

        let folder = format!("{}/{}", self.output, git_commit_hash());
        fs::create_dir_all(&folder).expect("could not create profiling folder");
        let output_file = format!("{folder}/routing-profiling-{}.csv", timestamp());
        println!("Writing profiling entries to file: {output_file}");

        let mut all: Vec<ProfilingEntry> = self
            .profiling_entries
            .iter()
            .flat_map(|e| e.lock().unwrap().clone())
            .collect();
        all.sort_by_key(|e| e.now);

        let mut w = BufWriter::new(File::create(&output_file).expect("could not create profiling file"));
        // CSVFormat.DEFAULT: comma separated, CRLF line endings, minimal quoting
        let mut write = || -> std::io::Result<()> {
            write!(
                w,
                "thread,now,departure_time,from,to,start,duration_ns,travel_time_s,request_id\r\n"
            )?;
            for e in &all {
                write!(
                    w,
                    "{},{},{},{},{},{},{},{},{}\r\n",
                    e.thread,
                    e.now,
                    e.departure_time,
                    csv_field(&e.from),
                    csv_field(&e.to),
                    e.start,
                    e.duration,
                    e.travel_time,
                    unsigned_decimal(&e.request_id),
                )?;
            }
            w.flush()
        };
        write().expect("could not write profiling file");
    }
}

/// One router thread (Java: pool thread "router-i" with ThreadLocal<RoutingModule>).
fn router_thread(
    i: usize,
    tt: Arc<MatsimTimetable>,
    jobs: flume::Receiver<Job>,
    profiling_entries: Arc<Vec<Mutex<Vec<ProfilingEntry>>>>,
    profile: bool,
    clock: Instant,
    ready: mpsc::Sender<()>,
) {
    // RoutingServicePH.init: eager per-thread router state
    let mut cache: RaptorCache = RaptorCache::for_timetable(&*tt);
    ready.send(()).unwrap();

    let mut last_now: i64 = -1;
    while let Ok((request, reply)) = jobs.recv() {
        let now = ns_to_s(request.now_ns);
        if i == 0 && last_now < now && last_now / 3600 != now / 3600 {
            println!("Received route request for simulation hour {:02}:00", now / 3600);
            last_now = now;
        }

        let start = Instant::now();
        // createRaptorRequest: a missing coordinate is read as (0, 0) by protobuf-java
        let from = request.from.clone().unwrap_or_default();
        let to = request.to.clone().unwrap_or_default();
        let plan_elements = tt.calc_route(
            &mut cache,
            (from.x, from.y),
            (to.x, to.y),
            &request.from_link_id,
            &request.to_link_id,
            ns_to_s(request.departure_time_ns) as u32,
        );
        let response = convert_to_proto_response(plan_elements, request.request_id.clone());
        let travel_time: i64 = response.legs.iter().map(|l| ns_to_s(l.trav_time_ns.unwrap_or(0))).sum();
        let _ = reply.send(response);

        if profile {
            let end = Instant::now();
            profiling_entries[i].lock().unwrap().push(ProfilingEntry {
                thread: i,
                now,
                departure_time: ns_to_s(request.departure_time_ns),
                from: request.from_link_id,
                to: request.to_link_id,
                start: (start - clock).as_nanos(),
                duration: (end - start).as_nanos(),
                travel_time,
                request_id: request.request_id,
            });
        }
    }
}

fn convert_to_proto_response(plan_elements: Vec<PlanElement>, request_id: Vec<u8>) -> routing::Response {
    let mut response = routing::Response {
        legs: vec![],
        activities: vec![],
        request_id,
    };
    for element in plan_elements {
        match element {
            PlanElement::Activity(activity) => response.activities.push(activity),
            PlanElement::Leg(mut leg) => {
                leg.routing_mode = "pt".to_string(); // set by hand, the Raptor does not set it
                response.legs.push(leg);
            }
        }
    }
    response
}

fn ns_to_s(ns: u64) -> i64 {
    (ns / NANO_SEC_PER_SEC) as i64
}

// ------------------------------------------------------------
// Main (RoutingServerPH)
// ------------------------------------------------------------

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args();
    println!(
        "Starting server with schedule: {}, network: {}, output: {}, threads: {}, profile: {}",
        args.schedule, args.network, args.output, args.threads, args.profile
    );
    fs::create_dir_all(&args.output)?;

    let tt = Arc::new(MatsimTimetable::new(&args.schedule, &args.network));
    println!("{} stops, {} routes", tt.n_stops(), tt.n_routes());

    // Fixed pool of router threads fed by an unbounded queue (Executors.newFixedThreadPool).
    println!("Initializing {} threads", args.threads);
    let (job_tx, job_rx) = flume::unbounded::<Job>();
    let profiling_entries = Arc::new((0..args.threads).map(|_| Mutex::new(vec![])).collect::<Vec<_>>());
    let clock = Instant::now();
    let (ready_tx, ready_rx) = mpsc::channel();
    for i in 0..args.threads {
        let (tt, rx, entries, ready) = (
            Arc::clone(&tt),
            job_rx.clone(),
            Arc::clone(&profiling_entries),
            ready_tx.clone(),
        );
        let profile = args.profile;
        std::thread::Builder::new()
            .name(format!("router-{i}"))
            .spawn(move || router_thread(i, tt, rx, entries, profile, clock, ready))?;
    }
    for _ in 0..args.threads {
        ready_rx.recv()?; // wait until every thread is initialized, like f.get()
    }

    let shutdown = Arc::new(Notify::new());
    let service = RoutingServicePH {
        jobs: job_tx,
        profiling_entries,
        output: args.output,
        profile: args.profile,
        shutdown: Arc::clone(&shutdown),
        dummy: true,
    };

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let address = SocketAddr::from(([0, 0, 0, 0], PORT));
    println!("Server started on port {PORT}");

    runtime.block_on(async move {
        // Graceful: stop accepting calls and let in-flight ones finish,
        // but force exit after 10 s (awaitTermination(10s) + shutdownNow).
        let signal = async move {
            shutdown.notified().await;
            println!("Running shutdown hook");
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(10));
                std::process::exit(0);
            });
        };
        Server::builder()
            .tcp_nodelay(true)
            .add_service(RoutingServiceServer::new(service))
            .serve_with_shutdown(address, signal)
            .await
    })?;

    println!("Server stopped");
    std::process::exit(0);
}

// ------------------------------------------------------------
// Small helpers for the profiling file
// ------------------------------------------------------------

/// Java: GitInfo.commitHash()
fn git_commit_hash() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// yyyy-MM-dd_HH-mm-ss (UTC; Java uses local time)
fn timestamp() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil_from_days (H. Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}_{:02}-{:02}-{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Java: new BigInteger(1, bytes).toString()
fn unsigned_decimal(bytes: &[u8]) -> String {
    let mut digits = vec![0u8]; // base 10, least significant first
    for &b in bytes {
        let mut carry = u32::from(b);
        for d in digits.iter_mut() {
            let v = u32::from(*d) * 256 + carry;
            *d = (v % 10) as u8;
            carry = v / 10;
        }
        while carry > 0 {
            digits.push((carry % 10) as u8);
            carry /= 10;
        }
    }
    digits.iter().rev().map(|d| char::from(b'0' + d)).collect()
}

/// Commons CSV minimal quoting
fn csv_field(s: &str) -> String {
    let needs_quotes =
        s.starts_with(|c: char| c <= '#') || s.ends_with(|c: char| c <= ' ') || s.contains([',', '"', '\r', '\n']);
    if needs_quotes {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}
