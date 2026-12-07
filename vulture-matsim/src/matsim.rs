use std::collections::HashMap;
use std::path::Path;

use rust_qsim::simulation::id::Id;
use rust_qsim::simulation::pt::{TransitRoute, TransitSchedule, TransitStopFacility};
use vulture::{Duration, RouteIdx, SecondOfDay, StopIdx, Timetable, TripIdx};

const MAX_WALK_DISTANCE: f64 = 500.0;
const MAX_WALK_SQ: f64 = MAX_WALK_DISTANCE * MAX_WALK_DISTANCE;
const WALK_SPEED: f64 = 0.83; // m/s (3 km/h)

// Safety net against absurd bounding boxes (outlier stops far away).
const MAX_GRID_CELLS: usize = 1 << 26;

#[inline]
fn off(n: usize) -> u32 {
    u32::try_from(n).expect("offset exceeds u32")
}

#[inline]
fn walk_secs(d_sq: f64) -> Duration {
    Duration::from_secs((d_sq.sqrt() / WALK_SPEED) as u32)
}

// ------------------------------------------------------------
// Morton order (used to renumber stops spatially)
// ------------------------------------------------------------

fn spread(v: u32) -> u64 {
    let mut x = v as u64;
    x = (x | (x << 16)) & 0x0000_FFFF_0000_FFFF;
    x = (x | (x << 8)) & 0x00FF_00FF_00FF_00FF;
    x = (x | (x << 4)) & 0x0F0F_0F0F_0F0F_0F0F;
    x = (x | (x << 2)) & 0x3333_3333_3333_3333;
    x = (x | (x << 1)) & 0x5555_5555_5555_5555;
    x
}

fn morton(x: u32, y: u32) -> u64 {
    spread(x) | (spread(y) << 1)
}

// ------------------------------------------------------------
// Dense spatial grid (CSR, row-major: x varies fastest)
// ------------------------------------------------------------

#[derive(Clone, Copy)]
struct GridEntry {
    x: f64,
    y: f64,
    stop: u32,
}

struct Grid {
    min_cx: i64,
    min_cy: i64,
    w: i64,
    h: i64,
    cell_off: Vec<u32>, // w*h + 1
    entries: Vec<GridEntry>,
}

impl Grid {
    fn new(pts: &[(f64, f64)]) -> Self {
        let cell = |v: f64| (v / MAX_WALK_DISTANCE).floor() as i64;

        if pts.is_empty() {
            return Grid { min_cx: 0, min_cy: 0, w: 1, h: 1, cell_off: vec![0, 0], entries: vec![] };
        }

        let (mut min_cx, mut max_cx, mut min_cy, mut max_cy) = (i64::MAX, i64::MIN, i64::MAX, i64::MIN);
        for &(x, y) in pts {
            let (cx, cy) = (cell(x), cell(y));
            min_cx = min_cx.min(cx);
            max_cx = max_cx.max(cx);
            min_cy = min_cy.min(cy);
            max_cy = max_cy.max(cy);
        }
        let w = max_cx - min_cx + 1;
        let h = max_cy - min_cy + 1;
        assert!(
            (w as usize).saturating_mul(h as usize) <= MAX_GRID_CELLS,
            "stop bounding box too large for a dense grid ({w} x {h})"
        );

        let n_cells = (w * h) as usize;
        let idx = |x: f64, y: f64| ((cell(y) - min_cy) * w + (cell(x) - min_cx)) as usize;

        // counting sort into CSR
        let mut cell_off = vec![0u32; n_cells + 1];
        for &(x, y) in pts {
            cell_off[idx(x, y) + 1] += 1;
        }
        for i in 0..n_cells {
            cell_off[i + 1] += cell_off[i];
        }
        let mut fill = cell_off.clone();
        let mut entries = vec![GridEntry { x: 0.0, y: 0.0, stop: 0 }; pts.len()];
        for (s, &(x, y)) in pts.iter().enumerate() {
            let c = idx(x, y);
            entries[fill[c] as usize] = GridEntry { x, y, stop: s as u32 };
            fill[c] += 1;
        }

        Grid { min_cx, min_cy, w, h, cell_off, entries }
    }

    /// Calls `f(entry, squared_distance)` for every stop within MAX_WALK_DISTANCE.
    /// The 3 cells of a row are contiguous in memory, so this scans 3 slices.
    #[inline]
    fn for_each_near<F: FnMut(&GridEntry, f64)>(&self, x: f64, y: f64, mut f: F) {
        let cx = (x / MAX_WALK_DISTANCE).floor() as i64 - self.min_cx;
        let cy = (y / MAX_WALK_DISTANCE).floor() as i64 - self.min_cy;

        let x0 = (cx - 1).max(0);
        let x1 = (cx + 1).min(self.w - 1);
        if x0 > x1 {
            return;
        }

        for ry in (cy - 1).max(0)..=(cy + 1).min(self.h - 1) {
            let row = ry * self.w;
            let start = self.cell_off[(row + x0) as usize] as usize;
            let end = self.cell_off[(row + x1 + 1) as usize] as usize;
            for e in &self.entries[start..end] {
                let dx = e.x - x;
                let dy = e.y - y;
                let d_sq = dx * dx + dy * dy;
                if d_sq <= MAX_WALK_SQ {
                    f(e, d_sq);
                }
            }
        }
    }
}

// ------------------------------------------------------------
// Timetable
// ------------------------------------------------------------

pub struct MatsimTimetable {
    // ---- routes (CSR) ----
    route_stop_off: Vec<u32>, // n_routes + 1, into route_stops
    route_stops: Vec<StopIdx>,
    route_trip_off: Vec<u32>, // n_routes + 1, global trip index range of each route
    route_st_off: Vec<u32>,   // n_routes + 1, start of the route's block in stop_times / dep_by_pos

    // ---- trips (global index = route's range start + rank by departure) ----
    trip_base: Vec<u32>,       // trip -> start in stop_times (trip-major: [trip][pos])
    stop_times: Vec<[u32; 2]>, // [arrival, departure]
    dep_by_pos: Vec<u32>,      // per route position-major: [pos][trip], for binary search

    // ---- routes serving a stop (CSR) ----
    ras_off: Vec<u32>,
    ras_data: Vec<(RouteIdx, u32)>,

    // ---- footpaths (CSR, sorted by target per stop) ----
    fp_off: Vec<u32>,
    fp_to: Vec<StopIdx>,
    fp_dur: Vec<Duration>,

    // ---- MATSim <-> vulture id mapping ----
    stop_names: Vec<Id<TransitStopFacility>>,
    route_names: Vec<Id<TransitRoute>>,
    pub stop_ids: HashMap<Id<TransitStopFacility>, StopIdx>,

    // ---- coordinate -> stop lookup ----
    grid: Grid,
}

impl MatsimTimetable {
    pub fn from_file(path: &str) -> Self {
        let schedule = TransitSchedule::from_file(Path::new(path));
        Self::build(&schedule)
    }

    pub fn build(schedule: &TransitSchedule) -> Self {
        // ---- stops, renumbered in Morton order for cache locality ----
        let mut facs: Vec<(Id<TransitStopFacility>, f64, f64)> = schedule
            .facilities()
            .iter()
            .map(|(id, f)| (id.clone(), f.coord.x, f.coord.y))
            .collect();

        let (min_x, min_y) = facs
            .iter()
            .fold((f64::MAX, f64::MAX), |(ax, ay), f| (ax.min(f.1), ay.min(f.2)));
        facs.sort_by_cached_key(|f| {
            morton(((f.1 - min_x) / 50.0) as u32, ((f.2 - min_y) / 50.0) as u32)
        });

        let n_stops = facs.len();
        let mut stop_ids = HashMap::with_capacity(n_stops);
        let mut stop_names = Vec::with_capacity(n_stops);
        let mut pts = Vec::with_capacity(n_stops);
        for (i, (id, x, y)) in facs.into_iter().enumerate() {
            stop_ids.insert(id.clone(), StopIdx::new(i as u32));
            stop_names.push(id);
            pts.push((x, y));
        }

        // ---- routes & trips, flattened ----
        let mut route_names = Vec::new();
        let mut route_stop_off = vec![0u32];
        let mut route_stops: Vec<StopIdx> = Vec::new();
        let mut route_trip_off = vec![0u32];
        let mut route_st_off = vec![0u32];
        let mut trip_base: Vec<u32> = Vec::new();
        let mut stop_times: Vec<[u32; 2]> = Vec::new();
        let mut dep_by_pos: Vec<u32> = Vec::new();
        let mut routes_at_stop: Vec<Vec<(RouteIdx, u32)>> = vec![Vec::new(); n_stops];

        let mut tmp: Vec<[u32; 2]> = Vec::new(); // reused scratch, original trip order
        let mut order: Vec<usize> = Vec::new();

        for (_, line) in schedule.lines() {
            for (route_id, route) in line.routes.iter() {
                let n = route.stops.len();
                let nt = route.departures.len();
                // Routes without trips can never be boarded; dropping them
                // saves RAPTOR from scanning them.
                if n < 2 || nt == 0 {
                    continue;
                }
                let rid = RouteIdx::new(route_names.len() as u32);

                // stops + routes_at_stop
                for (pos, stop) in route.stops.iter().enumerate() {
                    let s = stop_ids[&stop.facility_id];
                    route_stops.push(s);

                    // vulture contract: each route once per stop, at its EARLIEST position
                    let at_stop = &mut routes_at_stop[s.get() as usize];
                    if at_stop.last().map_or(true, |&(r, _)| r != rid) {
                        at_stop.push((rid, pos as u32));
                    }
                }

                // stop times for all trips (original order)
                tmp.clear();
                for dep in route.departures.iter() {
                    let base = dep.departure_time.as_secs();
                    for stop in route.stops.iter() {
                        // MATSim often omits one of the two offsets; fall back to the other
                        let arr = stop
                            .arrival_offset
                            .or(stop.departure_offset)
                            .expect("stop has neither arrival nor departure offset");
                        let dpt = stop.departure_offset.or(stop.arrival_offset).unwrap();
                        tmp.push([
                            (arr.as_secs() + base) as u32,
                            (dpt.as_secs() + base) as u32,
                        ]);
                    }
                }

                // trips sorted by departure at position 0 (stable, like before)
                order.clear();
                order.extend(0..nt);
                order.sort_by_key(|&i| tmp[i * n][1]);

                let st_start = stop_times.len();
                let dep_start = dep_by_pos.len();
                debug_assert_eq!(st_start, dep_start);
                dep_by_pos.resize(dep_start + n * nt, 0);

                for (k, &i) in order.iter().enumerate() {
                    trip_base.push(off(st_start + k * n));
                    let row = &tmp[i * n..(i + 1) * n];
                    stop_times.extend_from_slice(row);
                    for (p, st) in row.iter().enumerate() {
                        dep_by_pos[dep_start + p * nt + k] = st[1];
                    }
                }

                route_names.push(route_id.clone());
                route_stop_off.push(off(route_stops.len()));
                route_trip_off.push(off(trip_base.len()));
                route_st_off.push(off(stop_times.len()));
            }
        }

        // routes_at_stop -> CSR
        let mut ras_off = Vec::with_capacity(n_stops + 1);
        let mut ras_data = Vec::with_capacity(routes_at_stop.iter().map(Vec::len).sum());
        ras_off.push(0u32);
        for v in &routes_at_stop {
            ras_data.extend_from_slice(v);
            ras_off.push(off(ras_data.len()));
        }
        drop(routes_at_stop);

        // ---- footpaths via the dense grid ----
        let grid = Grid::new(&pts);

        let mut fp_off = Vec::with_capacity(n_stops + 1);
        let mut fp_to: Vec<StopIdx> = Vec::new();
        let mut fp_dur: Vec<Duration> = Vec::new();
        let mut buf: Vec<(StopIdx, Duration)> = Vec::new();
        fp_off.push(0u32);
        for (s, &(x, y)) in pts.iter().enumerate() {
            buf.clear();
            grid.for_each_near(x, y, |e, d_sq| {
                if e.stop as usize != s {
                    buf.push((StopIdx::new(e.stop), walk_secs(d_sq)));
                }
            });
            buf.sort_unstable_by_key(|&(to, _)| to);
            for &(to, d) in &buf {
                fp_to.push(to);
                fp_dur.push(d);
            }
            fp_off.push(off(fp_to.len()));
        }

        MatsimTimetable {
            route_stop_off,
            route_stops,
            route_trip_off,
            route_st_off,
            trip_base,
            stop_times,
            dep_by_pos,
            ras_off,
            ras_data,
            fp_off,
            fp_to,
            fp_dur,
            stop_names,
            route_names,
            stop_ids,
            grid,
        }
    }

    /// All stops within walking distance of a coordinate, with the walk time.
    /// Pass the result to `.from(..)` / `.to(..)`.
    pub fn stops_near(&self, x: f64, y: f64) -> Vec<(StopIdx, Duration)> {
        let mut out = Vec::new();
        self.stops_near_into(x, y, &mut out);
        out
    }

    /// Same as `stops_near`, but appends into a caller-owned buffer (no allocation
    /// when the buffer is reused). Clears the buffer first.
    pub fn stops_near_into(&self, x: f64, y: f64, out: &mut Vec<(StopIdx, Duration)>) {
        out.clear();
        self.grid.for_each_near(x, y, |e, d_sq| {
            out.push((StopIdx::new(e.stop), walk_secs(d_sq)));
        });
    }

    pub fn stop_name(&self, s: StopIdx) -> &Id<TransitStopFacility> {
        &self.stop_names[s.get() as usize]
    }

    pub fn route_name(&self, r: RouteIdx) -> &Id<TransitRoute> {
        &self.route_names[r.get() as usize]
    }
}

impl Timetable for MatsimTimetable {
    fn n_stops(&self) -> usize {
        self.stop_names.len()
    }

    fn n_routes(&self) -> usize {
        self.route_names.len()
    }

    #[inline]
    fn get_routes_serving_stop(&self, stop: StopIdx) -> &[(RouteIdx, u32)] {
        let s = stop.get() as usize;
        &self.ras_data[self.ras_off[s] as usize..self.ras_off[s + 1] as usize]
    }

    #[inline]
    fn get_stops_after(&self, route: RouteIdx, pos: u32) -> &[StopIdx] {
        let r = route.get() as usize;
        let start = self.route_stop_off[r] as usize + pos as usize;
        let end = self.route_stop_off[r + 1] as usize;
        &self.route_stops[start..end]
    }

    #[inline]
    fn stop_at(&self, route: RouteIdx, pos: u32) -> StopIdx {
        let r = route.get() as usize;
        self.route_stops[self.route_stop_off[r] as usize + pos as usize]
    }

    #[inline]
    fn get_earliest_trip(&self, route: RouteIdx, at: SecondOfDay, pos: u32) -> Option<TripIdx> {
        let r = route.get() as usize;
        let t0 = self.route_trip_off[r] as usize;
        let n = self.route_trip_off[r + 1] as usize - t0;

        // position-major: all departures at `pos` are one contiguous, sorted slice
        let base = self.route_st_off[r] as usize + pos as usize * n;
        let deps = &self.dep_by_pos[base..base + n];

        let at = at.as_secs();
        // trips are shifted copies of one pattern -> no overtaking -> binary search is sound
        let i = deps.partition_point(|&d| d < at);
        if i < n {
            Some(TripIdx::new((t0 + i) as u32))
        } else {
            None
        }
    }

    #[inline]
    fn get_arrival_time(&self, trip: TripIdx, pos: u32) -> SecondOfDay {
        let b = self.trip_base[trip.get() as usize] as usize;
        SecondOfDay::from_secs(self.stop_times[b + pos as usize][0])
    }

    #[inline]
    fn get_departure_time(&self, trip: TripIdx, pos: u32) -> SecondOfDay {
        let b = self.trip_base[trip.get() as usize] as usize;
        SecondOfDay::from_secs(self.stop_times[b + pos as usize][1])
    }

    #[inline]
    fn get_footpaths_from(&self, stop: StopIdx) -> &[StopIdx] {
        let s = stop.get() as usize;
        &self.fp_to[self.fp_off[s] as usize..self.fp_off[s + 1] as usize]
    }

    #[inline]
    fn get_transfer_time(&self, from: StopIdx, to: StopIdx) -> Duration {
        let f = from.get() as usize;
        let (a, b) = (self.fp_off[f] as usize, self.fp_off[f + 1] as usize);
        match self.fp_to[a..b].binary_search(&to) {
            Ok(i) => self.fp_dur[a + i],
            Err(_) => Duration::MAX,
        }
    }
}
