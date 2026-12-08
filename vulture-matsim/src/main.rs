mod matsim;

use std::sync::Arc;

use matsim::MatsimTimetable;
use tokio::sync::{oneshot, Notify};
use tonic::{transport::Server, Request, Response, Status};
use vulture::{RaptorCachePool, SecondOfDay, Timetable, Transfers};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// Generated from the SAME routing.proto the Java server uses.
pub mod routing {
    tonic::include_proto!("routing");
}

use routing::routing_service_server::{RoutingService, RoutingServiceServer};
use routing::{leg, GenericRoute, Leg, Request as RouteRequest, Response as RouteResponse};

// ------------------------------------------------------------
// Configuration
// ------------------------------------------------------------

const TIMETABLE_PATH: &str = "data/berlin-v7.1-10pct_transitSchedule.xml";
const ADDRESS: &str = "0.0.0.0:50052";

// Same value as `maxTransfers` in SwissRailRaptorCore.calcLeastCostRoute.
// (Java additionally stops 2 rounds after the first arrival; RAPTOR here stops
// when no stop improves anymore.)

// Thanks claude. This is the biggest questionmark so far. 
// How can i create comparable restults for Java and Rust.
// I assume the stop after 2 rounds to be much faster than 20 rounds.
const MAX_TRANSFERS: u8 = 10;

const JOB_QUEUE_CAPACITY: usize = 4096;
const DEFAULT_IO_THREADS: usize = 4;
const NS_PER_SEC: u64 = 1_000_000_000;

// ------------------------------------------------------------
// Types
// ------------------------------------------------------------

struct Job {
    from: (f64, f64),
    to: (f64, f64),
    departure_secs: u32,
}

/// Reply = earliest arrival (seconds), or None if no journey exists.
type JobMessage = (Job, oneshot::Sender<Option<u64>>);

// ------------------------------------------------------------
// Service
// ------------------------------------------------------------

#[derive(Clone)]
struct MyRoutingService {
    jobs: flume::Sender<JobMessage>, // queue into the dedicated compute threads
    shutdown: Arc<Notify>,
}

#[tonic::async_trait]
impl RoutingService for MyRoutingService {
    async fn get_route(
        &self,
        request: Request<RouteRequest>,
    ) -> Result<Response<RouteResponse>, Status> {
        let req = request.into_inner();

        let from = req
            .from
            .ok_or_else(|| Status::invalid_argument("Missing `from` coordinate"))?;
        let to = req
            .to
            .ok_or_else(|| Status::invalid_argument("Missing `to` coordinate"))?;

        let departure_secs = req.departure_time_ns / NS_PER_SEC;
        let departure_secs_u32 = u32::try_from(departure_secs)
            .map_err(|_| Status::invalid_argument("departure_time_ns out of range"))?;

        // hand the job to a compute thread and wait for its answer
        let (reply_tx, reply_rx) = oneshot::channel();
        let job = Job {
            from: (from.x, from.y),
            to: (to.x, to.y),
            departure_secs: departure_secs_u32,
        };
        self.jobs
            .send_async((job, reply_tx))
            .await
            .map_err(|_| Status::unavailable("compute pool shut down"))?;
        let arrival = reply_rx
            .await
            .map_err(|_| Status::internal("compute worker dropped the request"))?;

        // No journey -> OK with no legs (see notes: check what the Java server does here).
        let legs = match arrival {
            Some(arrival_secs) => {
                let trav_ns = arrival_secs.saturating_sub(departure_secs) * NS_PER_SEC;
                vec![Leg {
                    mode: "pt".to_string(),
                    routing_mode: "pt".to_string(),
                    dep_time_ns: Some(req.departure_time_ns),
                    trav_time_ns: Some(trav_ns),
                    attributes: Default::default(),
                    route: Some(leg::Route::GenericRoute(GenericRoute {
                        start_link: req.from_link_id,
                        end_link: req.to_link_id,
                        trav_time_ns: Some(trav_ns),
                        distance: None,
                        veh_id: None,
                    })),
                }]
            }
            None => vec![],
        };

        Ok(Response::new(RouteResponse {
            legs,
            activities: vec![],
            request_id: req.request_id, // echoed, like the Java server
        }))
    }

    async fn shutdown(&self, _: Request<()>) -> Result<Response<()>, Status> {
        self.shutdown.notify_one();
        Ok(Response::new(()))
    }
}

// ------------------------------------------------------------
// Main
// ------------------------------------------------------------

fn parse_arg(n: usize) -> Option<usize> {
    std::env::args()
        .nth(n)
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // arg 1: compute threads, arg 2: gRPC/IO threads
    let compute_threads = parse_arg(1).unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(8)
    });
    let io_threads = parse_arg(2).unwrap_or(DEFAULT_IO_THREADS);
    println!("Compute threads: {compute_threads}, IO threads: {io_threads}");

    // Load timetable once (before the runtime exists).
    let timetable = Arc::new(MatsimTimetable::from_file(TIMETABLE_PATH));
    println!("{} stops, {} routes", timetable.n_stops(), timetable.n_routes());

    let cache_pool = Arc::new(RaptorCachePool::for_timetable(&*timetable));

    // ---- dedicated compute threads ----
    let (job_tx, job_rx) = flume::bounded::<JobMessage>(JOB_QUEUE_CAPACITY);
    let core_ids = core_affinity::get_core_ids().unwrap_or_default();

    for i in 0..compute_threads {
        let rx = job_rx.clone();
        let timetable = Arc::clone(&timetable);
        let cache_pool = Arc::clone(&cache_pool);
        let core = core_ids.get(i % core_ids.len().max(1)).copied();

        std::thread::Builder::new()
            .name(format!("raptor-{i}"))
            .spawn(move || {
                if let Some(core) = core {
                    core_affinity::set_for_current(core);
                }

                // Checked out once, held for the thread's lifetime.
                let mut cache = cache_pool.checkout();

                while let Ok((job, reply)) = rx.recv() {
                    let origins = timetable.stops_near(job.from.0, job.from.1);
                    let targets = timetable.stops_near(job.to.0, job.to.1);

                    let result = if origins.is_empty() || targets.is_empty() {
                        None
                    } else {
                        timetable
                            .query()
                            .from(origins)
                            .to(targets)
                            .max_transfers(Transfers::from(MAX_TRANSFERS))
                            .depart_at(SecondOfDay::from_secs(job.departure_secs))
                            .run_with_cache(&mut cache)
                            .into_iter()
                            .map(|j| u64::from(j.arrival().as_secs()))
                            .min()
                    };

                    let _ = reply.send(result);
                }
            })?;
    }
    drop(job_rx);

    // ---- async runtime for gRPC only ----
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(io_threads)
        .enable_all()
        .build()?;

    let shutdown = Arc::new(Notify::new());
    let service = MyRoutingService {
        jobs: job_tx,
        shutdown: Arc::clone(&shutdown),
    };

    let address = ADDRESS.parse()?;
    println!("Vulture routing server listening on {address}");

    runtime.block_on(async move {
        Server::builder()
            .tcp_nodelay(true)
            .add_service(RoutingServiceServer::new(service))
            .serve_with_shutdown(address, async move { shutdown.notified().await })
            .await
    })?;

    Ok(())
}
