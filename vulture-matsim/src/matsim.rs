//! MATSim transit schedule as a vulture `Timetable`, plus `calc_route`, which
//! mirrors `SwissRailRaptor.calcRoute` + `SwissRailRaptorRoutingModule` as they
//! run with `berlin-v6.4-10pct.config.xml` (non-intermodal walk access/egress).
//!
//! Java references are given as `Class.method` next to the code they mirror.

use std::collections::HashMap;
use std::path::Path;

use rust_qsim::simulation::id::Id;
use rust_qsim::simulation::pt::{TransitLine, TransitRoute, TransitSchedule, TransitStopFacility};
use rust_qsim::simulation::scenario::network::{Link, Network};
use vulture::{Duration, Journey, RaptorCache, RouteIdx, SecondOfDay, StopIdx, Timetable, TripIdx};

use crate::routing::{
    Activity, AttributeValue, Coordinate, GenericRoute, Leg, PtRoute, PtRouteDescription, attribute_value, leg,
};

// ------------------------------------------------------------
// Parameters: config values and the MATSim defaults they fall back to
// ------------------------------------------------------------

/// transitRouter.searchRadius (default)
const SEARCH_RADIUS: f64 = 1000.0;
/// transitRouter.extensionRadius (default)
const EXTENSION_RADIUS: f64 = 200.0;
/// transitRouter.maxBeelineWalkConnectionDistance (config)
const MAX_BEELINE_WALK_CONNECTION_DISTANCE: f64 = 300.0;
/// transitRouter.directWalkFactor (config)
const DIRECT_WALK_FACTOR: f64 = 1.0;
/// routing.teleportedModeParameters[walk] (config)
const BEELINE_DISTANCE_FACTOR: f64 = 1.3;
const WALK_SPEED: f64 = 1.23;
/// RaptorUtils.createStaticConfig: teleportedModeSpeed / beelineDistanceFactor
const BEELINE_WALK_SPEED: f64 = WALK_SPEED / BEELINE_DISTANCE_FACTOR;

/// Cost per second of walking, waiting and riding. pt and walk have
/// marginalUtilityOfTraveling = 0 and waitingPt falls back to pt, so every
/// second costs -(0 - performing) / 3600 with performing = 6.88.
const COST_PER_S: f64 = 6.88 / 3600.0;
/// DefaultRaptorTransferCostCalculator with RaptorUtils.createParameters:
/// -scoring.utilityOfLineSwitch (default -1) per transfer.
const TRANSFER_COST: f64 = 1.0;

/// SwissRailRaptorCore.calcLeastCostRoute: maxTransfers = 20, i.e. rounds
/// k = 0..=20, i.e. up to 21 boardings (vulture counts boardings).
const MAX_BOARDINGS: u8 = 21;
/// SwissRailRaptorCore.calcLeastCostRoute: maxTransfersAfterFirstArrival
const MAX_TRANSFERS_AFTER_FIRST_ARRIVAL: usize = 2;
/// SwissRailRaptorConfigGroup.transferWalkMargin (default)
const TRANSFER_WALK_MARGIN: u32 = 5;

const NANO_SEC_PER_SEC: u64 = 1_000_000_000;
const GRID_CELL: f64 = 1000.0;

/// What `RoutingModule.calcRoute` returns in Java: legs and stage activities.
pub enum PlanElement {
    Leg(Leg),
    Activity(Activity),
}

/// One pt leg of a journey: the trip ridden and the route positions where the
/// rider boards and alights. See `MatsimTimetable::rides`.
struct Ride {
    route: RouteIdx,
    board: StopIdx,
    alight: StopIdx,
    trip: TripIdx,
    board_pos: u32,
    alight_pos: u32,
    arrive: u32,
}

// ------------------------------------------------------------
// Spatial grid (stands in for the QuadTree in SwissRailRaptorData)
// ------------------------------------------------------------

struct Grid {
    min_cx: i64,
    min_cy: i64,
    w: i64,
    h: i64,
    cell_off: Vec<u32>,
    cell_stops: Vec<u32>,
}

fn cell(v: f64) -> i64 {
    (v / GRID_CELL).floor() as i64
}

impl Grid {
    fn new(xy: &[(f64, f64)]) -> Self {
        let (mut x0, mut x1, mut y0, mut y1) = (i64::MAX, i64::MIN, i64::MAX, i64::MIN);
        for &(x, y) in xy {
            (x0, x1) = (x0.min(cell(x)), x1.max(cell(x)));
            (y0, y1) = (y0.min(cell(y)), y1.max(cell(y)));
        }
        if xy.is_empty() {
            (x0, x1, y0, y1) = (0, 0, 0, 0);
        }
        let (w, h) = (x1 - x0 + 1, y1 - y0 + 1);
        let idx = |x: f64, y: f64| ((cell(y) - y0) * w + (cell(x) - x0)) as usize;

        let mut cell_off = vec![0u32; (w * h) as usize + 1];
        for &(x, y) in xy {
            cell_off[idx(x, y) + 1] += 1;
        }
        for i in 1..cell_off.len() {
            cell_off[i] += cell_off[i - 1];
        }
        let mut fill = cell_off.clone();
        let mut cell_stops = vec![0u32; xy.len()];
        for (s, &(x, y)) in xy.iter().enumerate() {
            let c = idx(x, y);
            cell_stops[fill[c] as usize] = s as u32;
            fill[c] += 1;
        }
        Grid {
            min_cx: x0,
            min_cy: y0,
            w,
            h,
            cell_off,
            cell_stops,
        }
    }
}

/// CoordUtils.calcEuclideanDistance: sqrt(dx² + dy²). Not `hypot`, which rounds
/// differently in the last bit and made distances differ from Java's in the last digit.
fn dist(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (a.0 - b.0, a.1 - b.1);
    (dx * dx + dy * dy).sqrt()
}

/// Distance of a walking transfer between two stops. Java reports these rounded up
/// to whole metres (e.g. 99.002 -> 100, 87.93 -> 88), so we round up too.
fn transfer_distance(beeline: f64) -> f64 {
    (beeline * BEELINE_DISTANCE_FACTOR).ceil()
}

/// DefaultRaptorStopFinder.findAccessStops: ceil(beeline / beelineWalkSpeed)
fn walk_time(beeline: f64) -> Duration {
    Duration::from_secs((beeline / BEELINE_WALK_SPEED).ceil() as u32)
}

/// RoutingServicePH.sToNs: (long) s * 1e9
fn s_to_ns(s: f64) -> u64 {
    (s as u64) * NANO_SEC_PER_SEC
}

// ------------------------------------------------------------
// Timetable (mirrors SwissRailRaptorData: routes, route stops, departures)
// ------------------------------------------------------------

pub struct MatsimTimetable {
    // stops: only facilities served by a route, numbered in first-seen order
    stop_ids: Vec<Id<TransitStopFacility>>,
    stop_xy: Vec<(f64, f64)>,
    stop_links: Vec<String>,
    grid: Grid,

    // routes, with their route stops flattened (index = route_stop_off[r] + pos)
    line_ids: Vec<Id<TransitLine>>,
    route_ids: Vec<Id<TransitRoute>>,
    route_stop_off: Vec<u32>,
    route_stops: Vec<StopIdx>,
    arrival_offset: Vec<u32>,
    departure_offset: Vec<u32>,
    allow_boarding: Vec<bool>,
    allow_alighting: Vec<bool>,
    distance_along_route: Vec<f64>,

    // departures, sorted by time per route (index = trip)
    route_trip_off: Vec<u32>,
    trip_departure: Vec<u32>,
    trip_route: Vec<u32>,

    // routes serving a stop, at their earliest position (vulture contract)
    ras_off: Vec<u32>,
    ras: Vec<(RouteIdx, u32)>,

    // walking transfers between stops, sorted by target
    fp_off: Vec<u32>,
    fp_to: Vec<StopIdx>,
    fp_time: Vec<Duration>,
    fp_distance: Vec<f64>,
}

impl MatsimTimetable {
    pub fn new(schedule_file: &str, network_file: &str) -> Self {
        let schedule = TransitSchedule::from_file(Path::new(schedule_file));
        // The network is only needed for the pt leg distances (distanceAlongRoute).
        let link_length: HashMap<Id<Link>, f64> = Network::from_file_as_is(Path::new(network_file))
            .links()
            .into_iter()
            .map(|l| (l.id.clone(), l.length))
            .collect();

        let mut tt = MatsimTimetable {
            stop_ids: vec![],
            stop_xy: vec![],
            stop_links: vec![],
            grid: Grid::new(&[]),
            line_ids: vec![],
            route_ids: vec![],
            route_stop_off: vec![0],
            route_stops: vec![],
            arrival_offset: vec![],
            departure_offset: vec![],
            allow_boarding: vec![],
            allow_alighting: vec![],
            distance_along_route: vec![],
            route_trip_off: vec![0],
            trip_departure: vec![],
            trip_route: vec![],
            ras_off: vec![0],
            ras: vec![],
            fp_off: vec![0],
            fp_to: vec![],
            fp_time: vec![],
            fp_distance: vec![],
        };
        let mut stop_index: HashMap<Id<TransitStopFacility>, StopIdx> = HashMap::new();
        let mut stop_link_ids: Vec<Option<Id<Link>>> = vec![];
        let mut routes_at_stop: Vec<Vec<(RouteIdx, u32)>> = vec![];

        // SwissRailRaptorData.create
        for line in schedule.lines().values() {
            for route in line.routes.values() {
                let rid = RouteIdx::new(tt.route_ids.len() as u32);

                let mut links = route.network_route.iter();
                let mut current_link = links.next();
                let mut distance: f64 = 0.0;

                for (pos, rs) in route.stops.iter().enumerate() {
                    let s = *stop_index.entry(rs.facility_id.clone()).or_insert_with(|| {
                        let f = schedule.get_facility(&rs.facility_id);
                        tt.stop_ids.push(f.id.clone());
                        tt.stop_xy.push((f.coord.x, f.coord.y));
                        tt.stop_links.push(
                            f.link_ref_id
                                .as_ref()
                                .map_or(String::new(), |l| l.external().to_string()),
                        );
                        stop_link_ids.push(f.link_ref_id.clone());
                        routes_at_stop.push(vec![]);
                        StopIdx::new(tt.stop_ids.len() as u32 - 1)
                    });

                    // distanceAlongRoute: sum of link lengths up to the stop's link
                    let stop_link = stop_link_ids[s.get() as usize].as_ref();
                    while !distance.is_nan() && current_link != stop_link {
                        match links.next() {
                            Some(l) => {
                                current_link = Some(l);
                                distance += link_length.get(l).copied().unwrap_or(f64::NAN);
                            }
                            None => distance = f64::NAN,
                        }
                    }

                    // MATSim often omits one of the two offsets; RRouteStop falls back to the other
                    let arr = rs
                        .arrival_offset
                        .or(rs.departure_offset)
                        .expect("route stop without offsets");
                    let dep = rs.departure_offset.or(rs.arrival_offset).unwrap();

                    tt.route_stops.push(s);
                    tt.arrival_offset.push(arr.as_secs() as u32);
                    tt.departure_offset.push(dep.as_secs() as u32);
                    tt.allow_boarding.push(rs.allow_boarding);
                    tt.allow_alighting.push(rs.allow_alighting);
                    tt.distance_along_route.push(distance);

                    let at_stop = &mut routes_at_stop[s.get() as usize];
                    if at_stop.last().map_or(true, |&(r, _)| r != rid) {
                        at_stop.push((rid, pos as u32));
                    }
                }

                let mut departures: Vec<u32> = route
                    .departures
                    .iter()
                    .map(|d| d.departure_time.as_secs() as u32)
                    .collect();
                departures.sort_unstable();
                tt.trip_route
                    .extend(std::iter::repeat(rid.get()).take(departures.len()));
                tt.trip_departure.extend(departures);

                tt.line_ids.push(line.id.clone());
                tt.route_ids.push(route.id.clone());
                tt.route_stop_off.push(tt.route_stops.len() as u32);
                tt.route_trip_off.push(tt.trip_departure.len() as u32);
            }
        }

        for v in routes_at_stop {
            tt.ras.extend(v);
            tt.ras_off.push(tt.ras.len() as u32);
        }
        tt.grid = Grid::new(&tt.stop_xy);

        // SwissRailRaptorData.calculateRouteStopTransfers: all stops within
        // maxBeelineWalkConnectionDistance, time = beeline / beelineWalkSpeed
        // (minimalTransferTime = additionalTransferTime = 0), then the
        // schedule's minimal transfer times on top.
        let mut footpaths: Vec<Vec<(StopIdx, Duration, f64)>> = (0..tt.stop_ids.len())
            .map(|s| {
                let (x, y) = tt.stop_xy[s];
                tt.disk(x, y, MAX_BEELINE_WALK_CONNECTION_DISTANCE)
                    .into_iter()
                    .filter(|&(to, _)| to.get() as usize != s) // same stop: vulture transfers there for free
                    .map(|(to, d)| (to, walk_time(d), transfer_distance(d)))
                    .collect()
            })
            .collect();

        for mtt in schedule.minimal_transfer_times() {
            let (Some(&from), Some(&to)) = (stop_index.get(&mtt.from_stop), stop_index.get(&mtt.to_stop)) else {
                continue;
            };
            if from == to {
                continue; // vulture has no transfer time at the same stop
            }
            let time = Duration::from_secs(mtt.transfer_time.ceil() as u32);
            let list = &mut footpaths[from.get() as usize];
            match list.iter_mut().find(|e| e.0 == to) {
                Some(e) => e.1 = time,
                None => {
                    let d = dist(tt.stop_xy[from.get() as usize], tt.stop_xy[to.get() as usize]);
                    list.push((to, time, transfer_distance(d)));
                }
            }
        }

        for mut list in footpaths {
            list.sort_unstable_by_key(|e| e.0);
            for (to, time, distance) in list {
                tt.fp_to.push(to);
                tt.fp_time.push(time);
                tt.fp_distance.push(distance);
            }
            tt.fp_off.push(tt.fp_to.len() as u32);
        }

        tt
    }

    /// QuadTree.getDisk: all stops within `r` (inclusive), with their beeline distance.
    fn disk(&self, x: f64, y: f64, r: f64) -> Vec<(StopIdx, f64)> {
        let g = &self.grid;
        let mut out = vec![];
        let xs = (cell(x - r) - g.min_cx).max(0)..=(cell(x + r) - g.min_cx).min(g.w - 1);
        for cy in (cell(y - r) - g.min_cy).max(0)..=(cell(y + r) - g.min_cy).min(g.h - 1) {
            for cx in xs.clone() {
                let c = (cy * g.w + cx) as usize;
                for &s in &g.cell_stops[g.cell_off[c] as usize..g.cell_off[c + 1] as usize] {
                    let d = dist((x, y), self.stop_xy[s as usize]);
                    if d <= r {
                        out.push((StopIdx::new(s), d));
                    }
                }
            }
        }
        out
    }

    /// DefaultRaptorStopFinder.findNearbyStops + findAccessStops/findEgressStops
    fn find_stops(&self, x: f64, y: f64) -> Vec<(StopIdx, Duration)> {
        let mut stops = self.disk(x, y, SEARCH_RADIUS);
        if stops.len() < 2 {
            // rare, so a linear scan stands in for QuadTree.getClosest
            let nearest = self
                .stop_xy
                .iter()
                .map(|&p| dist((x, y), p))
                .fold(f64::INFINITY, f64::min);
            if nearest.is_finite() {
                stops = self.disk(x, y, nearest + EXTENSION_RADIUS);
            }
        }
        stops.into_iter().map(|(s, d)| (s, walk_time(d))).collect()
    }

    /// SwissRailRaptor.calcRoute + SwissRailRaptorRoutingModule.fillWithActivities
    pub fn calc_route(
        &self,
        cache: &mut RaptorCache,
        from: (f64, f64),
        to: (f64, f64),
        from_link: &str,
        to_link: &str,
        departure: u32,
    ) -> Vec<PlanElement> {
        let access = self.find_stops(from.0, from.1);
        let egress = self.find_stops(to.0, to.1);
        let dep = SecondOfDay::from_secs(departure);

        // vulture returns the Pareto set over (arrival, boardings). Every second
        // costs the same and each transfer adds a fixed cost, so Java's least-cost
        // route is the cheapest member of that set.
        // Runs on `NoWalkBeforeBoarding` instead of `self` (added by Claude): vulture
        // walks from the access stops before round 1, Java does not. Those walks
        // pruned Java's journey (p157, p256, p357).
        let journeys = if access.is_empty() || egress.is_empty() {
            vec![]
        } else {
            NoWalkBeforeBoarding::new(self)
                .query()
                .from(&access)
                .to(&egress)
                .max_transfers(MAX_BOARDINGS)
                .depart_at(dep)
                .run_with_cache(cache)
        };

        // Java stops searching 2 rounds after the first round that reaches a destination.
        let first_arrival = journeys
            .iter()
            .map(|j| j.plan.len())
            .filter(|&n| n > 0)
            .min()
            .unwrap_or(0);
        let mut candidates: Vec<&Journey> = journeys
            .iter()
            .filter(|j| !j.plan.is_empty() && j.plan.len() <= first_arrival + MAX_TRANSFERS_AFTER_FIRST_ARRIVAL)
            .collect();
        candidates.sort_by_key(|j| j.plan.len()); // ties go to fewer transfers, like findLeastCostArrival

        // Cheapest journey that Java could also produce. A journey is skipped when
        // `rides` cannot rebuild it, which happens when it walks between stops
        // before its first boarding (vulture allows that, SwissRailRaptor does not)
        // or chains several footpaths in one transfer. Before, only the cheapest
        // journey was tried and a failure meant walking all the way, even when the
        // next journey was what Java returns (e.g. p132: M48 + U3).
        let mut best: Option<(&Journey, f64, Duration, Vec<Ride>)> = None;
        for j in candidates {
            let cost = Self::cost(j, dep);
            if best.as_ref().is_some_and(|b| cost >= b.1) {
                continue;
            }
            let origin_walk = access.iter().find(|a| a.0 == j.origin).map_or(Duration::ZERO, |a| a.1);
            if let Some(rides) = self.rides(j, departure, origin_walk) {
                best = Some((j, cost, origin_walk, rides));
            }
        }

        // SwissRailRaptor.createDirectWalk (not rounded up, unlike access/egress)
        let walk_seconds = dist(from, to) / BEELINE_WALK_SPEED;
        let walk_cost = walk_seconds * COST_PER_S;

        if let Some((j, cost, origin_walk, rides)) = best.filter(|b| walk_cost * DIRECT_WALK_FACTOR >= b.1) {
            return self.pt_plan(j, &rides, origin_walk, departure, (from, to), (from_link, to_link), cost);
        }

        let distance = dist(from, to) * BEELINE_DISTANCE_FACTOR;
        vec![PlanElement::Leg(walk_leg(
            departure,
            walk_seconds,
            from_link,
            to_link,
            distance,
            walk_cost,
        ))]
    }

    /// Recovers the trip and route positions of every pt leg of a journey
    /// (vulture's plan only holds route and alight stop per leg).
    ///
    /// Replaces vulture's `Journey::with_timing`, which boards at the position
    /// `get_routes_serving_stop` reports: the route's FIRST visit of the stop.
    /// Many routes list their first stop twice (e.g. N7: 356345, 356345, ...),
    /// with time in between; RAPTOR boards at the later visit, `with_timing` at
    /// the earlier one, where that trip has already left, so it took a later
    /// trip (often the next day) and the legs no longer matched the arrival.
    ///
    /// Like RAPTOR, this tries every visit of the boarding stop, and every stop
    /// one footpath away, and keeps the earliest arrival at the alight stop.
    fn rides(&self, j: &Journey, departure: u32, origin_walk: Duration) -> Option<Vec<Ride>> {
        let mut rides = Vec::with_capacity(j.plan.len());
        let mut stop = j.origin;
        let mut time = departure + origin_walk.as_secs();

        for (leg, &(route, alight)) in j.plan.iter().enumerate() {
            let r = route.get() as usize;
            let n_pos = self.route_stop_off[r + 1] - self.route_stop_off[r];
            let positions_of = |s: StopIdx| (0..n_pos).filter(move |&p| self.stop_at(route, p) == s);

            // Board where the rider is, or (after a pt leg) one footpath away.
            // SwissRailRaptorCore only handles transfers after exploring routes, so the
            // first leg must board at the access stop itself: vulture also walks from
            // access stops before the first boarding, Java never does.
            let footpaths = if leg == 0 { &[][..] } else { self.get_footpaths_from(stop) };
            let boarding_stops = std::iter::once((stop, 0))
                .chain(footpaths.iter().map(|&s| (s, self.get_transfer_time(stop, s).as_secs())));

            let mut best: Option<Ride> = None;
            for (board, walk) in boarding_stops {
                for board_pos in positions_of(board) {
                    let Some(trip) = self.get_earliest_trip(route, SecondOfDay::from_secs(time + walk), board_pos)
                    else {
                        continue;
                    };
                    let Some(alight_pos) = positions_of(alight)
                        .find(|&p| p > board_pos && self.allow_alighting[self.route_stop(route, p)])
                    else {
                        continue;
                    };
                    let arrive = self.get_arrival_time(trip, alight_pos).as_secs();
                    if best.as_ref().map_or(true, |b| arrive < b.arrive) {
                        best = Some(Ride { route, board, alight, trip, board_pos, alight_pos, arrive });
                    }
                }
            }

            let ride = best?;
            time = ride.arrive;
            stop = alight;
            rides.push(ride);
        }
        Some(rides)
    }

    /// Total cost of a journey as SwissRailRaptorCore computes it:
    /// travel cost + egress cost + transfer cost.
    fn cost(j: &Journey, dep: SecondOfDay) -> f64 {
        // a walk from the last alighting stop to another egress stop counts as a transfer too
        let walk_before_egress = j.plan.last().map(|p| p.1) != Some(j.target);
        let transfers = j.plan.len() - 1 + usize::from(walk_before_egress);
        COST_PER_S * (j.arrival() - dep).as_secs() as f64 + TRANSFER_COST * transfers as f64
    }

    /// SwissRailRaptorCore.createRaptorRoute + RaptorUtils.convertRouteToLegs +
    /// SwissRailRaptorRoutingModule.fillWithActivities:
    /// walk, (pt interaction, pt, pt interaction, walk)+
    #[allow(clippy::too_many_arguments)]
    fn pt_plan(
        &self,
        j: &Journey,
        legs: &[Ride],
        origin_walk: Duration,
        departure: u32,
        (from, to): ((f64, f64), (f64, f64)),
        (from_link, to_link): (&str, &str),
        cost: f64,
    ) -> Vec<PlanElement> {
        let mut out = vec![];

        // access walk to the first boarding stop, which is always the access stop
        // itself (`rides` allows no footpath before the first boarding, like Java)
        let first = legs[0].board;
        let mut time = departure + origin_walk.as_secs();
        let access_distance = dist(from, self.xy(j.origin)) * BEELINE_DISTANCE_FACTOR;
        out.push(PlanElement::Leg(walk_leg(
            departure,
            (time - departure) as f64,
            from_link,
            self.link(first),
            access_distance,
            cost,
        )));
        out.push(self.pt_interaction(first));

        for (i, l) in legs.iter().enumerate() {
            if i > 0 {
                // transfer walk; Java emits one even for a transfer at the same stop
                let prev = &legs[i - 1];
                let (walk, distance) = if prev.alight == l.board {
                    (0, 0.0)
                } else {
                    (
                        self.get_transfer_time(prev.alight, l.board).as_secs(),
                        self.footpath_distance(prev.alight, l.board),
                    )
                };
                // convertRouteToLegs shortens walks between two pt legs by transferWalkMargin
                let shortened = walk.saturating_sub(TRANSFER_WALK_MARGIN);
                out.push(PlanElement::Leg(walk_leg(
                    prev.arrive,
                    shortened as f64,
                    self.link(prev.alight),
                    self.link(l.board),
                    distance,
                    cost,
                )));
                out.push(self.pt_interaction(l.board));
                time = prev.arrive + walk;
            }
            out.push(PlanElement::Leg(self.pt_leg(l, time, cost)));
            out.push(self.pt_interaction(l.alight));
            time = l.arrive;
        }

        // egress walk; a footpath right before it is merged into it (createRaptorRoute),
        // keeping only the egress distance
        let last = legs.last().unwrap();
        let egress_distance = dist(self.xy(j.target), to) * BEELINE_DISTANCE_FACTOR;
        out.push(PlanElement::Leg(walk_leg(
            time,
            (j.arrival().as_secs() - time) as f64,
            self.link(last.alight),
            to_link,
            egress_distance,
            cost,
        )));
        out
    }

    /// RaptorUtils.convertRoutePart: the pt leg starts when the agent reaches the
    /// stop, so its travel time includes waiting.
    fn pt_leg(&self, l: &Ride, at_stop: u32, cost: f64) -> Leg {
        let r = l.route.get() as usize;
        let (board_pos, alight_pos) = (l.board_pos, l.alight_pos);
        let base = self.route_stop_off[r] as usize;

        // SwissRailRaptorCore.exploreRoute: boarding = max(agent arrival, vehicle arrival)
        let boarding = at_stop.max(self.get_arrival_time(l.trip, board_pos).as_secs());
        let trav_ns = s_to_ns((l.arrive - at_stop) as f64);
        let distance = self.distance_along_route[base + alight_pos as usize]
            - self.distance_along_route[base + board_pos as usize];

        Leg {
            mode: "pt".to_string(),
            routing_mode: String::new(),
            dep_time_ns: Some(s_to_ns(at_stop as f64)),
            trav_time_ns: Some(trav_ns),
            attributes: cost_attribute(cost),
            route: Some(leg::Route::PtRoute(PtRoute {
                delegate: Some(GenericRoute {
                    start_link: self.link(l.board).to_string(),
                    end_link: self.link(l.alight).to_string(),
                    trav_time_ns: Some(trav_ns),
                    distance: Some(distance),
                    veh_id: None,
                }),
                information: Some(PtRouteDescription {
                    transit_route_id: self.route_ids[r].external().to_string(),
                    boarding_time_ns: Some(s_to_ns(boarding as f64)),
                    transit_line_id: self.line_ids[r].external().to_string(),
                    access_facility_id: self.stop_ids[l.board.get() as usize].external().to_string(),
                    egress_facility_id: self.stop_ids[l.alight.get() as usize].external().to_string(),
                }),
            })),
        }
    }

    /// PopulationUtils.createStageActivityFromCoordLinkIdAndModePrefix(coord, link, "pt")
    fn pt_interaction(&self, stop: StopIdx) -> PlanElement {
        let (x, y) = self.xy(stop);
        PlanElement::Activity(Activity {
            act_type: "pt interaction".to_string(),
            link_id: self.link(stop).to_string(),
            coordinate: Some(Coordinate { x, y, z: None }),
            start_time_ns: None,
            end_time_ns: None,
            max_dur_ns: Some(0),
            attributes: Default::default(),
        })
    }

    fn xy(&self, s: StopIdx) -> (f64, f64) {
        self.stop_xy[s.get() as usize]
    }

    fn link(&self, s: StopIdx) -> &str {
        &self.stop_links[s.get() as usize]
    }

    fn footpath_distance(&self, from: StopIdx, to: StopIdx) -> f64 {
        let (a, b) = self.footpaths(from);
        self.fp_to[a..b]
            .binary_search(&to)
            .map_or(0.0, |i| self.fp_distance[a + i])
    }

    fn footpaths(&self, s: StopIdx) -> (usize, usize) {
        let s = s.get() as usize;
        (self.fp_off[s] as usize, self.fp_off[s + 1] as usize)
    }

    fn route_stop(&self, route: RouteIdx, pos: u32) -> usize {
        self.route_stop_off[route.get() as usize] as usize + pos as usize
    }

    fn trip_route_stop(&self, trip: TripIdx, pos: u32) -> usize {
        self.route_stop(RouteIdx::new(self.trip_route[trip.get() as usize]), pos)
    }
}

fn walk_leg(dep: u32, trav_s: f64, start_link: &str, end_link: &str, distance: f64, cost: f64) -> Leg {
    let trav_ns = s_to_ns(trav_s);
    Leg {
        mode: "walk".to_string(),
        routing_mode: String::new(),
        dep_time_ns: Some(s_to_ns(dep as f64)),
        trav_time_ns: Some(trav_ns),
        attributes: cost_attribute(cost),
        route: Some(leg::Route::GenericRoute(GenericRoute {
            start_link: start_link.to_string(),
            end_link: end_link.to_string(),
            trav_time_ns: Some(trav_ns),
            distance: Some(distance),
            veh_id: None,
        })),
    }
}

/// RaptorUtils.TOTAL_ROUTE_COST_ATTR_NAME, set on every leg
fn cost_attribute(cost: f64) -> HashMap<String, AttributeValue> {
    HashMap::from([(
        "totalRouteCost".to_string(),
        AttributeValue {
            r#type: Some(attribute_value::Type::DoubleValue(cost)),
        },
    )])
}

/// Added by Claude: `MatsimTimetable` for one query, with no footpaths until the
/// first round boards (SwissRailRaptorCore only calls handleTransfers after
/// exploring routes, unless access is intermodal).
///
/// vulture's `run_raptor_rounds` relaxes footpaths from the origins ("round 0")
/// before round 1, so it reaches stops by walking from access stops. Such a walk
/// can make a stop's label earlier than its own access walk, so vulture prunes
/// the journey Java takes and returns one that `rides` rejects. vulture has no
/// option to skip that relaxation, so this wrapper hides the footpaths until
/// round 1 builds its route queue (its first call of `get_routes_serving_stop`,
/// which comes right after the round-0 relaxation). From then on it serves the
/// footpaths of `MatsimTimetable` unchanged.
///
/// Relies on the call order in vulture's `run_raptor_rounds` (per-call
/// queries, rev f677d5b). Build a new one for every query.
struct NoWalkBeforeBoarding<'a> {
    tt: &'a MatsimTimetable,
    boarding_started: std::cell::Cell<bool>,
}

impl<'a> NoWalkBeforeBoarding<'a> {
    fn new(tt: &'a MatsimTimetable) -> Self {
        NoWalkBeforeBoarding { tt, boarding_started: std::cell::Cell::new(false) }
    }
}

impl Timetable for NoWalkBeforeBoarding<'_> {
    fn n_stops(&self) -> usize {
        self.tt.n_stops()
    }

    fn n_routes(&self) -> usize {
        self.tt.n_routes()
    }

    fn get_routes_serving_stop(&self, stop: StopIdx) -> &[(RouteIdx, u32)] {
        self.boarding_started.set(true);
        self.tt.get_routes_serving_stop(stop)
    }

    fn get_stops_after(&self, route: RouteIdx, pos: u32) -> &[StopIdx] {
        self.tt.get_stops_after(route, pos)
    }

    fn stop_at(&self, route: RouteIdx, pos: u32) -> StopIdx {
        self.tt.stop_at(route, pos)
    }

    fn get_earliest_trip(&self, route: RouteIdx, at: SecondOfDay, pos: u32) -> Option<TripIdx> {
        self.tt.get_earliest_trip(route, at, pos)
    }

    fn get_arrival_time(&self, trip: TripIdx, pos: u32) -> SecondOfDay {
        self.tt.get_arrival_time(trip, pos)
    }

    fn get_departure_time(&self, trip: TripIdx, pos: u32) -> SecondOfDay {
        self.tt.get_departure_time(trip, pos)
    }

    fn pickup_allowed(&self, trip: TripIdx, pos: u32) -> bool {
        self.tt.pickup_allowed(trip, pos)
    }

    fn drop_off_allowed(&self, trip: TripIdx, pos: u32) -> bool {
        self.tt.drop_off_allowed(trip, pos)
    }

    fn get_footpaths_from(&self, stop: StopIdx) -> &[StopIdx] {
        if self.boarding_started.get() { self.tt.get_footpaths_from(stop) } else { &[] }
    }

    fn get_transfer_time(&self, from: StopIdx, to: StopIdx) -> Duration {
        self.tt.get_transfer_time(from, to)
    }
}

impl Timetable for MatsimTimetable {
    fn n_stops(&self) -> usize {
        self.stop_ids.len()
    }

    fn n_routes(&self) -> usize {
        self.route_ids.len()
    }

    fn get_routes_serving_stop(&self, stop: StopIdx) -> &[(RouteIdx, u32)] {
        let s = stop.get() as usize;
        &self.ras[self.ras_off[s] as usize..self.ras_off[s + 1] as usize]
    }

    fn get_stops_after(&self, route: RouteIdx, pos: u32) -> &[StopIdx] {
        let end = self.route_stop_off[route.get() as usize + 1] as usize;
        &self.route_stops[self.route_stop(route, pos)..end]
    }

    fn stop_at(&self, route: RouteIdx, pos: u32) -> StopIdx {
        self.route_stops[self.route_stop(route, pos)]
    }

    /// SwissRailRaptorCore.findNextDepartureIndex: first departure at the route
    /// start that is >= time - departureOffset. Trips share their offsets, so
    /// they never overtake.
    fn get_earliest_trip(&self, route: RouteIdx, at: SecondOfDay, pos: u32) -> Option<TripIdx> {
        let rs = self.route_stop(route, pos);
        if !self.allow_boarding[rs] {
            return None;
        }
        let r = route.get() as usize;
        let (t0, t1) = (self.route_trip_off[r] as usize, self.route_trip_off[r + 1] as usize);
        let start = at.as_secs().saturating_sub(self.departure_offset[rs]);
        let i = t0 + self.trip_departure[t0..t1].partition_point(|&d| d < start);
        (i < t1).then(|| TripIdx::new(i as u32))
    }

    fn get_arrival_time(&self, trip: TripIdx, pos: u32) -> SecondOfDay {
        let rs = self.trip_route_stop(trip, pos);
        SecondOfDay::from_secs(self.trip_departure[trip.get() as usize] + self.arrival_offset[rs])
    }

    fn get_departure_time(&self, trip: TripIdx, pos: u32) -> SecondOfDay {
        let rs = self.trip_route_stop(trip, pos);
        SecondOfDay::from_secs(self.trip_departure[trip.get() as usize] + self.departure_offset[rs])
    }

    fn pickup_allowed(&self, trip: TripIdx, pos: u32) -> bool {
        self.allow_boarding[self.trip_route_stop(trip, pos)]
    }

    fn drop_off_allowed(&self, trip: TripIdx, pos: u32) -> bool {
        self.allow_alighting[self.trip_route_stop(trip, pos)]
    }

    fn get_footpaths_from(&self, stop: StopIdx) -> &[StopIdx] {
        let (a, b) = self.footpaths(stop);
        &self.fp_to[a..b]
    }

    fn get_transfer_time(&self, from: StopIdx, to: StopIdx) -> Duration {
        let (a, b) = self.footpaths(from);
        self.fp_to[a..b]
            .binary_search(&to)
            .map_or(Duration::MAX, |i| self.fp_time[a + i])
    }
}
