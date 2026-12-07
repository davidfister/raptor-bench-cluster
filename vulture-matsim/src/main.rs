mod matsim;

use std::sync::{Arc, RwLock};

use matsim::MatsimTimetable;
use rustc_hash::FxHashMap;
use tokio::sync::{oneshot, OnceCell};
use tonic::{transport::Server, Request, Response, Status};
use vulture::{RaptorCachePool, SecondOfDay, Timetable, Transfers};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub mod routing {
    tonic::include_proto!("routing");
}

use routing::routing_service_server::{RoutingService, RoutingServiceServer};
use routing::{Request as RouteRequest, Response as RouteResponse};

// ------------------------------------------------------------
// Configuration
// ------------------------------------------------------------

// Set to true only if you want to measure cache hits.
// Must be false when benchmarking RAPTOR throughput.
const CACHE_IDENTICAL_REQUESTS: bool = false;

const MAX_RESULT_CACHE_ENTRIES: usize = 4096;
const JOB_QUEUE_CAPACITY: usize = 4096;
const DEFAULT_IO_THREADS: usize = 4;

// ------------------------------------------------------------
// Types
// ------------------------------------------------------------

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct RouteKey {
    start_x: u64,
    start_y: u64,
    destination_x: u64,
    destination_y: u64,
    rounds: u8,
}

type CachedResult = Result<Option<u64>, String>;
type RouteCell = Arc<OnceCell<CachedResult>>;

struct Job {
    start_x: f64,
    start_y: f64,
    destination_x: f64,
    destination_y: f64,
    rounds: u8,
}

type JobMessage = (Job, oneshot::Sender<Option<u64>>);

// ------------------------------------------------------------
// Service
// ------------------------------------------------------------

#[derive(Clone)]
struct MyRoutingService {
    // Queue into the dedicated compute threads.
    jobs: flume::Sender<JobMessage>,

    // Only used when CACHE_IDENTICAL_REQUESTS is true.
    result_cache: Arc<RwLock<FxHashMap<RouteKey, RouteCell>>>,
}

impl MyRoutingService {
    fn get_or_create_cell(&self, key: RouteKey) -> RouteCell {
        if let Ok(cache) = self.result_cache.read() {
            if let Some(cell) = cache.get(&key) {
                return Arc::clone(cell);
            }
        }

        let Ok(mut cache) = self.result_cache.write() else {
            return Arc::new(OnceCell::new());
        };

        if !cache.contains_key(&key) && cache.len() >= MAX_RESULT_CACHE_ENTRIES {
            cache.clear();
        }

        Arc::clone(cache.entry(key).or_insert_with(|| Arc::new(OnceCell::new())))
    }

    async fn dispatch(&self, job: Job) -> CachedResult {
        let (reply_tx, reply_rx) = oneshot::channel();

        self.jobs
            .send_async((job, reply_tx))
            .await
            .map_err(|_| "compute pool shut down".to_string())?;

        reply_rx
            .await
            .map_err(|_| "compute worker dropped the request".to_string())
    }
}

#[tonic::async_trait]
impl RoutingService for MyRoutingService {
    async fn get_route(
        &self,
        request: Request<RouteRequest>,
    ) -> Result<Response<RouteResponse>, Status> {
        let request = request.into_inner();

        let start = request
            .start
            .ok_or_else(|| Status::invalid_argument("Missing start coordinate"))?;
        let destination = request
            .destination
            .ok_or_else(|| Status::invalid_argument("Missing destination coordinate"))?;
        let rounds = u8::try_from(request.rounds).map_err(|_| {
            Status::invalid_argument("Invalid rounds: expected a value between 0 and 255")
        })?;

        let job = Job {
            start_x: start.x as f64,
            start_y: start.y as f64,
            destination_x: destination.x as f64,
            destination_y: destination.y as f64,
            rounds,
        };

        let result: CachedResult = if CACHE_IDENTICAL_REQUESTS {
            let key = RouteKey {
                start_x: job.start_x.to_bits(),
                start_y: job.start_y.to_bits(),
                destination_x: job.destination_x.to_bits(),
                destination_y: job.destination_y.to_bits(),
                rounds,
            };
            let cell = self.get_or_create_cell(key);
            cell.get_or_init(|| self.dispatch(job)).await.clone()
        } else {
            self.dispatch(job).await
        };

        match result {
            Ok(Some(duration)) => Ok(Response::new(RouteResponse {
                duration_seconds: duration,
            })),
            Ok(None) => Err(Status::not_found(
                "No journey found between the requested coordinates",
            )),
            Err(error) => Err(Status::internal(error)),
        }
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

    println!(
        "Compute threads: {}, IO threads: {}",
        compute_threads, io_threads
    );

    // Load timetable once (before the runtime exists).
    let timetable = Arc::new(MatsimTimetable::from_file(
        "data/berlin-v7.1-10pct_transitSchedule.xml",
    ));
    println!("{} stops, {} routes", timetable.n_stops(), timetable.n_routes());

    let cache_pool = Arc::new(RaptorCachePool::for_timetable(&*timetable));
    println!("Vulture routing cache pool initialized");

    // ---- dedicated compute threads ----
    let (job_tx, job_rx) = flume::bounded::<JobMessage>(JOB_QUEUE_CAPACITY);
    let core_ids = core_affinity::get_core_ids().unwrap_or_default();

    for i in 0..compute_threads {
        let rx = job_rx.clone();
        let timetable = Arc::clone(&timetable);
        let cache_pool = Arc::clone(&cache_pool);
        let core = if core_ids.is_empty() {
            None
        } else {
            Some(core_ids[i % core_ids.len()])
        };

        std::thread::Builder::new()
            .name(format!("raptor-{i}"))
            .spawn(move || {
                if let Some(core) = core {
                    core_affinity::set_for_current(core);
                }

                // Checked out once, held for the thread's lifetime.
                let mut cache = cache_pool.checkout();

                while let Ok((job, reply)) = rx.recv() {
                    let origins = timetable.stops_near(job.start_x, job.start_y);
                    let targets = timetable.stops_near(job.destination_x, job.destination_y);

                    let result = if origins.is_empty() || targets.is_empty() {
                        None
                    } else {
                        timetable
                            .query()
                            .from(origins)
                            .to(targets)
                            .max_transfers(Transfers::from(job.rounds))
                            .depart_at(SecondOfDay::ZERO)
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

    let service = MyRoutingService {
        jobs: job_tx,
        result_cache: Arc::new(RwLock::new(FxHashMap::with_capacity_and_hasher(
            1024,
            Default::default(),
        ))),
    };

    let address = "0.0.0.0:50052".parse()?;
    println!("Vulture routing server listening on {}", address);

    runtime.block_on(async move {
        Server::builder()
            .tcp_nodelay(true)
            .initial_stream_window_size(Some(1 << 20))
            .initial_connection_window_size(Some(4 << 20))
            .http2_adaptive_window(Some(true))
            .max_concurrent_streams(Some(1024))
            .add_service(RoutingServiceServer::new(service))
            .serve(address)
            .await
    })?;

    Ok(())
}
