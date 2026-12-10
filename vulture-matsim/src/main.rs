//! gRPC routing server, like Java's RoutingServerPH: router threads answer the requests,
//! and Shutdown writes the profiling CSV of RoutingServicePH.

mod matsim;

use std::sync::{Arc, Mutex};
use std::time::Instant;

use matsim::Schedule;
use tokio::sync::{Notify, oneshot};
use tonic::{Request, Response, Status, transport::Server};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub mod routing {
    tonic::include_proto!("routing"); // from the routing.proto the Java server uses
}
use routing::routing_service_server::{RoutingService, RoutingServiceServer};

const PORT: u16 = 50052; // Java uses 50051
const NS: u64 = 1_000_000_000;

type Job = (routing::Request, oneshot::Sender<routing::Response>);

struct Service {
    jobs: flume::Sender<Job>,
    log: Arc<Log>,
    shutdown: Arc<Notify>,
    dummy: bool, // DUMMY=1: answer at once, to measure gRPC and the client alone
}

#[tonic::async_trait]
impl RoutingService for Service {
    async fn get_route(&self, request: Request<routing::Request>) -> Result<Response<routing::Response>, Status> {
        let request = request.into_inner();
        if self.dummy {
            return Ok(Response::new(routing::Response {
                request_id: request.request_id,
                ..Default::default()
            }));
        }
        let (reply, response) = oneshot::channel();
        self.jobs.send((request, reply)).unwrap();
        Ok(Response::new(response.await.unwrap()))
    }

    async fn shutdown(&self, _: Request<()>) -> Result<Response<()>, Status> {
        println!("Received shutdown request");
        self.log.write();
        self.shutdown.notify_one();
        Ok(Response::new(()))
    }
}

/// A router thread, like one of Java's pool threads with its own RoutingModule.
fn router(thread: usize, schedule: &Schedule, jobs: flume::Receiver<Job>, log: &Log) {
    let mut caches = schedule.caches();
    let mut last_hour = 0;
    for (request, reply) in jobs.iter() {
        let hour = request.now_ns / NS / 3600;
        if thread == 0 && hour > last_hour {
            println!("Received route request for simulation hour {hour:02}:00");
            last_hour = hour;
        }
        let start = Instant::now();
        let response = schedule.calc_route(&mut caches, &request);
        let travel_time: u64 = response.legs.iter().map(|l| l.trav_time_ns.unwrap_or(0) / NS).sum();
        let _ = reply.send(response);
        log.add(thread, &request, start, travel_time);
    }
}

/// RoutingServicePH's profiling CSV: one row per request, written on Shutdown.
struct Log {
    enabled: bool,
    folder: String,
    clock: Instant,
    rows: Mutex<Vec<(u64, String)>>, // (now, row)
}

impl Log {
    fn add(&self, thread: usize, r: &routing::Request, start: Instant, travel_time: u64) {
        if !self.enabled {
            return;
        }
        let (now, departure) = (r.now_ns / NS, r.departure_time_ns / NS);
        let (since_clock, duration) = ((start - self.clock).as_nanos(), start.elapsed().as_nanos());
        // Java writes request_id as new BigInteger(1, bytes); ids here have at most 16 bytes
        let id = r.request_id.iter().fold(0u128, |n, &b| n << 8 | b as u128);
        let row = format!(
            "{thread},{now},{departure},{},{},{since_clock},{duration},{travel_time},{id}\r\n",
            r.from_link_id, r.to_link_id
        );
        self.rows.lock().unwrap().push((now, row));
    }

    fn write(&self) {
        if !self.enabled {
            return;
        }
        let folder = format!("{}/{}", self.folder, command("git", &["rev-parse", "HEAD"]));
        let file = format!(
            "{folder}/routing-profiling-{}.csv",
            command("date", &["+%Y-%m-%d_%H-%M-%S"])
        );
        let mut rows = self.rows.lock().unwrap();
        rows.sort_by_key(|row| row.0);
        let mut csv = "thread,now,departure_time,from,to,start,duration_ns,travel_time_s,request_id\r\n".to_string();
        csv.extend(rows.iter().map(|row| row.1.as_str()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&file, csv).unwrap();
        println!("Wrote profiling entries to {file}");
    }
}

/// The trimmed output of a command, or "unknown".
fn command(program: &str, args: &[&str]) -> String {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success());
    output.map_or("unknown".to_string(), |o| {
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    })
}

fn main() {
    // RoutingServerPH's options; paths relative to vulture-matsim/
    let mut threads = 1;
    let mut output = "output".to_string();
    let mut schedule_file = "../external/config/berlin-v6.4-transitSchedule.xml.gz".to_string();
    let mut network_file = "../external/config/berlin-v6.4-network-with-pt.xml.gz".to_string();
    let mut profile = true;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().expect("option without value");
        match arg.as_str() {
            "--threads" => threads = value().parse().unwrap(),
            "--output" => output = value(),
            "--schedule" => schedule_file = value(),
            "--network" => network_file = value(),
            "--no-profile" => profile = false,
            n => threads = n.parse().expect("unknown option"), // bench-rust.sh passes a bare number
        }
    }

    let schedule = Arc::new(Schedule::new(&schedule_file, &network_file));
    let log = Arc::new(Log {
        enabled: profile,
        folder: output,
        clock: Instant::now(),
        rows: Mutex::new(vec![]),
    });
    let (jobs, queue) = flume::unbounded::<Job>();
    for thread in 0..threads {
        let (schedule, queue, log) = (schedule.clone(), queue.clone(), log.clone());
        std::thread::spawn(move || router(thread, &schedule, queue, &log));
    }

    let shutdown = Arc::new(Notify::new());
    let service = Service {
        jobs,
        log,
        shutdown: shutdown.clone(),
        dummy: std::env::var("DUMMY").is_ok(),
    };
    // like Java: after Shutdown, let running calls finish, but exit after 10 s at the latest
    let stop = async move {
        shutdown.notified().await;
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(10));
            std::process::exit(0);
        });
    };
    println!("Server started on port {PORT} with {threads} router threads");
    let server = Server::builder()
        .tcp_nodelay(true)
        .add_service(RoutingServiceServer::new(service));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime
        .block_on(server.serve_with_shutdown(([0, 0, 0, 0], PORT).into(), stop))
        .unwrap();
    std::process::exit(0); // the router threads would keep the process alive
}
