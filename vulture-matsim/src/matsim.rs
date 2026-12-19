//! The MATSim transit schedule as a vulture `Timetable`, and `calc_route`, which answers a
//! request like Java's SwissRailRaptor does with berlin-v6.4-10pct.config.xml.
//! `Class.method` names the Java code that a part mirrors.

use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;

use rust_qsim::simulation::pt::TransitSchedule;
use rust_qsim::simulation::scenario::network::Network;
use vulture::{Duration, Journey, RaptorCache, RouteIdx, SecondOfDay, StopIdx, Timetable, TripIdx};

use crate::routing::{
    Activity, AttributeValue, Coordinate, GenericRoute, Leg, PtRoute, PtRouteDescription, Request, Response,
    attribute_value, leg,
};

// The config's values, or MATSim's defaults where it has none.
const SEARCH_RADIUS: f64 = 1000.0; // transitRouter.searchRadius
const EXTENSION_RADIUS: f64 = 200.0; // transitRouter.extensionRadius
const MAX_TRANSFER_DISTANCE: f64 = 300.0; // transitRouter.maxBeelineWalkConnectionDistance
const BEELINE_FACTOR: f64 = 1.3; // walk: beelineDistanceFactor
const WALK_SPEED: f64 = 1.23 / BEELINE_FACTOR; // walk: teleportedModeSpeed, along the beeline
const COST_PER_S: f64 = 6.88 / 3600.0; // walking, waiting and riding all cost `performing`
const TRANSFER_COST: f64 = 1.0; // -scoring.utilityOfLineSwitch
const MAX_BOARDINGS: u8 = 21; // maxTransfers = 20
const ROUNDS_AFTER_FIRST_ARRIVAL: usize = 2; // maxTransfersAfterFirstArrival
const TRANSFER_WALK_MARGIN: u32 = 5; // transferWalkMargin
const NS: u64 = 1_000_000_000;

/// Stops and routes are split into what the search reads and what only the response
/// needs, so that the search data stays small and in the CPU cache (20 % faster).
#[derive(Default)]
pub struct Schedule {
    stops: Vec<Stop>,
    routes: Vec<Route>,
    trips: Vec<(RouteIdx, u32)>, // route and departure at its first stop; each route's trips sorted
    stop_info: Vec<StopInfo>,
    route_info: Vec<RouteInfo>,
}

#[derive(Default)]
struct Stop {
    routes: Vec<(RouteIdx, u32)>, // routes serving the stop, at their first position there
    footpaths: Vec<StopIdx>,      // sorted
    walks: Vec<(Duration, f64)>,  // time and distance of each footpath
}

#[derive(Default)]
struct Route {
    stops: Vec<StopIdx>,
    times: Vec<StopTime>,
    trips: Range<usize>,
}

struct StopTime {
    arrival: u32, // offsets from the trip's departure
    departure: u32,
    can_board: bool,
    can_alight: bool,
}

struct StopInfo {
    xy: (f64, f64),
    id: String,
    link: String,
}

struct RouteInfo {
    id: String,
    line_id: String,
    distance: Vec<f64>, // distanceAlongRoute of each stop
}

/// One pt leg of a journey: the trip and where the rider boards and alights.
struct Ride {
    route: RouteIdx,
    trip: TripIdx,
    board: StopIdx,
    alight: StopIdx,
    board_pos: usize,
    alight_pos: usize,
    arrive: u32,
}

impl Schedule {
    /// SwissRailRaptorData.create
    pub fn new(schedule_file: &str, network_file: &str) -> Self {
        let schedule = TransitSchedule::from_file(Path::new(schedule_file));
        let network = Network::from_file_as_is(Path::new(network_file));
        let link_length: HashMap<_, _> = network.links().into_iter().map(|l| (l.id.clone(), l.length)).collect();

        let mut s = Schedule::default();
        let mut stop_index = HashMap::new();
        for line in schedule.lines().values() {
            for transit_route in line.routes.values() {
                let r = RouteIdx::new(s.routes.len() as u32);
                let mut route = Route::default();
                let mut distances = vec![];
                let mut links = transit_route.network_route.iter();
                let mut link = links.next();
                let mut distance: f64 = 0.0;

                for (pos, route_stop) in transit_route.stops.iter().enumerate() {
                    let facility = schedule.get_facility(&route_stop.facility_id);
                    let stop = *stop_index.entry(facility.id.clone()).or_insert_with(|| {
                        s.stops.push(Stop::default());
                        let link = facility.link_ref_id.as_ref().map_or("", |l| l.external());
                        let (id, xy) = (facility.id.external().to_string(), (facility.coord.x, facility.coord.y));
                        s.stop_info.push(StopInfo {
                            xy,
                            id,
                            link: link.to_string(),
                        });
                        StopIdx::new(s.stops.len() as u32 - 1)
                    });
                    // the length of the links up to the stop's link, NaN if that is not on the route
                    while !distance.is_nan() && link != facility.link_ref_id.as_ref() {
                        link = links.next();
                        distance += link.and_then(|l| link_length.get(l)).copied().unwrap_or(f64::NAN);
                    }
                    distances.push(distance);
                    // RRouteStop: a missing offset falls back to the other one
                    let arrival = route_stop.arrival_offset.or(route_stop.departure_offset).unwrap();
                    let departure = route_stop.departure_offset.unwrap_or(arrival);
                    route.stops.push(stop);
                    route.times.push(StopTime {
                        arrival: arrival.as_secs() as u32,
                        departure: departure.as_secs() as u32,
                        can_board: route_stop.allow_boarding,
                        can_alight: route_stop.allow_alighting,
                    });
                    let routes_here = &mut s.stops[stop.get() as usize].routes;
                    if routes_here.last().map(|&(last, _)| last) != Some(r) {
                        routes_here.push((r, pos as u32));
                    }
                }

                let first_trip = s.trips.len();
                let departures = transit_route
                    .departures
                    .iter()
                    .map(|d| d.departure_time.as_secs() as u32);
                s.trips.extend(departures.map(|departure| (r, departure)));
                s.trips[first_trip..].sort_unstable_by_key(|&(_, departure)| departure);
                route.trips = first_trip..s.trips.len();
                s.routes.push(route);
                let (id, line_id) = (transit_route.id.external().to_string(), line.id.external().to_string());
                s.route_info.push(RouteInfo {
                    id,
                    line_id,
                    distance: distances,
                });
            }
        }

        // SwissRailRaptorData.calculateRouteStopTransfers: walks to all stops within
        // MAX_TRANSFER_DISTANCE (vulture transfers at the same stop for free), then the
        // schedule's minimal transfer times replace or add some.
        let mut footpaths: Vec<Vec<(StopIdx, Duration, f64)>> = (s.stop_info.iter().enumerate())
            .map(|(i, stop)| {
                (s.stops_within(stop.xy, MAX_TRANSFER_DISTANCE).into_iter())
                    .filter(|&(to, _)| to.get() as usize != i)
                    .map(|(to, beeline)| (to, walk_time(beeline), walk_distance(beeline)))
                    .collect()
            })
            .collect();
        for mtt in schedule.minimal_transfer_times() {
            let (Some(&from), Some(&to)) = (stop_index.get(&mtt.from_stop), stop_index.get(&mtt.to_stop)) else {
                continue;
            };
            if from == to {
                continue; // vulture has no transfer time within a stop
            }
            let time = Duration::from_secs(mtt.transfer_time.ceil() as u32);
            let list = &mut footpaths[from.get() as usize];
            match list.iter_mut().find(|f| f.0 == to) {
                Some(f) => f.1 = time,
                None => list.push((to, time, walk_distance(dist(s.info(from).xy, s.info(to).xy)))),
            }
        }
        for (stop, mut list) in s.stops.iter_mut().zip(footpaths) {
            list.sort_unstable_by_key(|f| f.0);
            stop.footpaths = list.iter().map(|f| f.0).collect();
            stop.walks = list.iter().map(|f| (f.1, f.2)).collect();
        }
        s
    }

    pub fn caches(&self) -> [RaptorCache; 2] {
        let new = || RaptorCache::with_capacity(self.stops.len() as u32, self.routes.len() as u32);
        [new(), new()]
    }

    /// SwissRailRaptor.calcRoute + SwissRailRaptorRoutingModule.fillWithActivities
    pub fn calc_route(&self, caches: &mut [RaptorCache; 2], request: &Request) -> Response {
        let (from, to) = coordinates(request);
        let departure = (request.departure_time_ns / NS) as u32;
        let access = self.find_stops(from);
        let egress = self.find_stops(to);
        let journeys = self.journeys(caches, &access, &egress, departure);

        // Java stops 2 rounds after the first round that reaches the destination and takes
        // the cheapest route (ties: fewer transfers). Skip journeys that `rides` cannot
        // rebuild: they chain footpaths, which Java does not.
        
        // The comment above is mostly outdated as the vulture fork now also uses the heuristic. 
        // I keep it for now because i ran the tests on the cluster with this.
        let last_round = first_arrival(&journeys).unwrap_or(0) + ROUNDS_AFTER_FIRST_ARRIVAL;
        let mut candidates: Vec<(f64, &Journey)> = (journeys.iter())
            .filter(|j| !j.plan.is_empty() && j.plan.len() <= last_round)
            .map(|j| (cost(j, departure), j))
            .collect();
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.plan.len().cmp(&b.1.plan.len())));
        let start = |j: &Journey| departure + walk_time(dist(from, self.info(j.origin).xy)).as_secs();
        let best = (candidates.into_iter()).find_map(|(cost, j)| Some((cost, j, self.rides(j, start(j))?)));

        // SwissRailRaptor.createDirectWalk (not rounded up, unlike access and egress walks)
        let walk_seconds = dist(from, to) / WALK_SPEED;
        let walk_cost = walk_seconds * COST_PER_S;
        match best {
            Some((cost, j, rides)) if cost <= walk_cost => {
                self.pt_plan(Plan::new(request, cost), request, j, &rides, start(j))
            }
            _ => {
                let mut plan = Plan::new(request, walk_cost);
                let (from_link, to_link, distance) = (&request.from_link_id, &request.to_link_id, dist(from, to));
                plan.walk(departure, walk_seconds, from_link, to_link, distance * BEELINE_FACTOR);
                plan.response
            }
        }
    }

    /// vulture's Pareto-optimal journeys over (arrival, boardings), per egress stop.
    fn journeys(
        &self,
        caches: &mut [RaptorCache; 2],
        access: &[(StopIdx, Duration)],
        egress: &[(StopIdx, Duration)],
        departure: u32,
    ) -> Vec<Journey> {
        let search = |cache: &mut RaptorCache, max_boardings: u8| -> Vec<Journey> {
            (Search {
                schedule: self,
                walking_allowed: Cell::new(false),
            }
            .query())
            .from(access)
            .to(egress)
            .max_transfers(max_boardings)
            .depart_at(SecondOfDay::from_secs(departure))
            .run_with_cache(cache)
        };
        // Clearing the labels of all MAX_BOARDINGS rounds takes about 10 % of a search. A search
        // ends 2 rounds after the first one that reaches the destination, so if that is within
        // 6 rounds, a search of 6 rounds gives the same result.
        let journeys = search(&mut caches[0], 6);
        match first_arrival(&journeys) {
            Some(n) if n + ROUNDS_AFTER_FIRST_ARRIVAL <= 6 => journeys,
            _ => search(&mut caches[1], MAX_BOARDINGS),
        }
    }

    /// The trips of a journey: vulture's plan has only route and alight stop per leg. Like
    /// RAPTOR, try every visit of the stop (vulture's `with_timing` takes the first, but e.g.
    /// N7 visits its first stop twice) and, after a pt leg, every stop one footpath away.
    fn rides(&self, j: &Journey, start: u32) -> Option<Vec<Ride>> {
        let mut rides: Vec<Ride> = vec![];
        let (mut stop, mut time) = (j.origin, start);
        for &(r, alight) in &j.plan {
            let route = self.route(r);
            let positions = |s| (0..route.stops.len()).filter(move |&p| route.stops[p] == s);
            let mut boarding_stops = vec![(stop, 0)];
            if !rides.is_empty() {
                // Java never walks before the first boarding
                let here = self.stop(stop);
                boarding_stops.extend(here.footpaths.iter().zip(&here.walks).map(|(&s, w)| (s, w.0.as_secs())));
            }

            let mut best: Option<Ride> = None;
            for (board, walk) in boarding_stops {
                for board_pos in positions(board) {
                    let Some(trip) = self.earliest_trip(r, time + walk, board_pos) else {
                        continue;
                    };
                    let Some(alight_pos) = positions(alight).find(|&p| p > board_pos && route.times[p].can_alight)
                    else {
                        continue;
                    };
                    let arrive = self.arrival(trip, alight_pos);
                    if best.as_ref().is_none_or(|b| arrive < b.arrive) {
                        best = Some(Ride {
                            route: r,
                            trip,
                            board,
                            alight,
                            board_pos,
                            alight_pos,
                            arrive,
                        });
                    }
                }
            }
            let ride = best?;
            (stop, time) = (alight, ride.arrive);
            rides.push(ride);
        }
        Some(rides)
    }

    /// RaptorUtils.convertRouteToLegs + fillWithActivities: walk, (pt interaction, pt, pt interaction, walk)+
    fn pt_plan(&self, mut plan: Plan, request: &Request, j: &Journey, rides: &[Ride], start: u32) -> Response {
        let ((from, to), departure) = (coordinates(request), (request.departure_time_ns / NS) as u32);
        let (from_link, to_link) = (&request.from_link_id, &request.to_link_id);
        let first = self.info(j.origin);
        plan.walk(
            departure,
            (start - departure) as f64,
            from_link,
            &first.link,
            dist(from, first.xy) * BEELINE_FACTOR,
        );
        plan.interaction(first);
        let mut time = start;

        for (i, ride) in rides.iter().enumerate() {
            if i > 0 {
                // Java writes a transfer walk even within a stop, and shortens it by the margin
                let prev = &rides[i - 1];
                let (walk, distance) = self
                    .walk(prev.alight, ride.board)
                    .map_or((0, 0.0), |w| (w.0.as_secs(), w.1));
                let (seconds, links) = (walk.saturating_sub(TRANSFER_WALK_MARGIN), (prev.alight, ride.board));
                plan.walk(
                    prev.arrive,
                    seconds as f64,
                    &self.info(links.0).link,
                    &self.info(links.1).link,
                    distance,
                );
                plan.interaction(self.info(ride.board));
                time = prev.arrive + walk;
            }
            self.pt_leg(&mut plan, ride, time);
            plan.interaction(self.info(ride.alight));
            time = ride.arrive;
        }

        // a footpath right before the egress walk is merged into it (createRaptorRoute)
        let last = self.info(rides.last().unwrap().alight);
        let (seconds, distance) = (j.arrival().as_secs() - time, dist(self.info(j.target).xy, to));
        plan.walk(time, seconds as f64, &last.link, to_link, distance * BEELINE_FACTOR);
        plan.response
    }

    /// RaptorUtils.convertRoutePart: the leg starts when the rider reaches the stop, so it includes waiting.
    fn pt_leg(&self, plan: &mut Plan, ride: &Ride, at_stop: u32) {
        let route = &self.route_info[ride.route.get() as usize];
        let (board, alight) = (self.info(ride.board), self.info(ride.alight));
        let information = PtRouteDescription {
            transit_route_id: route.id.clone(),
            boarding_time_ns: Some(at_stop.max(self.arrival(ride.trip, ride.board_pos)) as u64 * NS),
            transit_line_id: route.line_id.clone(),
            access_facility_id: board.id.clone(),
            egress_facility_id: alight.id.clone(),
        };
        let (seconds, distance) = (
            ride.arrive - at_stop,
            route.distance[ride.alight_pos] - route.distance[ride.board_pos],
        );
        plan.leg(
            at_stop,
            seconds as f64,
            &board.link,
            &alight.link,
            distance,
            Some(information),
        );
    }

    /// DefaultRaptorStopFinder: the stops within SEARCH_RADIUS, or if fewer than 2,
    /// within EXTENSION_RADIUS beyond the nearest one.
    fn find_stops(&self, xy: (f64, f64)) -> Vec<(StopIdx, Duration)> {
        let mut stops = self.stops_within(xy, SEARCH_RADIUS);
        if stops.len() < 2 {
            let nearest = self
                .stop_info
                .iter()
                .map(|s| dist(xy, s.xy))
                .fold(f64::INFINITY, f64::min);
            stops = self.stops_within(xy, nearest + EXTENSION_RADIUS);
        }
        stops.into_iter().map(|(s, beeline)| (s, walk_time(beeline))).collect()
    }

    /// The stops within `radius`, ordered by 1 km grid cell and index, as the grid that used to
    /// stand in for Java's QuadTree returned them: vulture breaks ties by this order.
    fn stops_within(&self, xy: (f64, f64), radius: f64) -> Vec<(StopIdx, f64)> {
        let mut stops: Vec<_> = (self.stop_info.iter().enumerate())
            .map(|(i, s)| (StopIdx::new(i as u32), dist(xy, s.xy)))
            .filter(|&(_, d)| d <= radius)
            .collect();
        let cell = |(x, y): (f64, f64)| ((y / 1000.0).floor() as i64, (x / 1000.0).floor() as i64);
        stops.sort_by_key(|&(s, _)| (cell(self.info(s).xy), s));
        stops
    }

    fn stop(&self, s: StopIdx) -> &Stop {
        &self.stops[s.get() as usize]
    }

    fn info(&self, s: StopIdx) -> &StopInfo {
        &self.stop_info[s.get() as usize]
    }

    fn route(&self, r: RouteIdx) -> &Route {
        &self.routes[r.get() as usize]
    }

    /// The trip's departure at its first stop, and the offsets and rules at `pos`.
    fn times(&self, trip: TripIdx, pos: usize) -> (u32, &StopTime) {
        let (r, departure) = self.trips[trip.get() as usize];
        (departure, &self.route(r).times[pos])
    }

    fn arrival(&self, trip: TripIdx, pos: usize) -> u32 {
        let (departure, times) = self.times(trip, pos);
        departure + times.arrival
    }

    /// Time and distance of the footpath from `from` to `to`, if there is one.
    fn walk(&self, from: StopIdx, to: StopIdx) -> Option<(Duration, f64)> {
        let stop = self.stop(from);
        stop.footpaths.binary_search(&to).ok().map(|i| stop.walks[i])
    }

    /// SwissRailRaptorCore.findNextDepartureIndex: the first trip that leaves its first stop at
    /// or after `time` minus the offset of `pos`. Trips share their offsets, so none overtakes.
    fn earliest_trip(&self, r: RouteIdx, time: u32, pos: usize) -> Option<TripIdx> {
        let route = self.route(r);
        if !route.times[pos].can_board {
            return None;
        }
        let start = time.saturating_sub(route.times[pos].departure);
        let trip = route.trips.start + self.trips[route.trips.clone()].partition_point(|&(_, d)| d < start);
        (trip < route.trips.end).then(|| TripIdx::new(trip as u32))
    }
}

/// The schedule as vulture sees it during one search. vulture walks from the origins
/// before round 1, but Java never walks before the first boarding, and such walks made
/// vulture prune Java's route. vulture has no option for this, so `Search` hides the
/// footpaths until round 1 asks for the routes at a stop (vulture's order at rev f677d5b).
struct Search<'a> {
    schedule: &'a Schedule,
    walking_allowed: Cell<bool>,
}

impl Timetable for Search<'_> {
    fn n_stops(&self) -> usize {
        self.schedule.stops.len()
    }

    fn n_routes(&self) -> usize {
        self.schedule.routes.len()
    }

    fn get_routes_serving_stop(&self, stop: StopIdx) -> &[(RouteIdx, u32)] {
        self.walking_allowed.set(true);
        &self.schedule.stop(stop).routes
    }

    fn get_stops_after(&self, route: RouteIdx, pos: u32) -> &[StopIdx] {
        &self.schedule.route(route).stops[pos as usize..]
    }

    fn stop_at(&self, route: RouteIdx, pos: u32) -> StopIdx {
        self.schedule.route(route).stops[pos as usize]
    }

    fn get_earliest_trip(&self, route: RouteIdx, at: SecondOfDay, pos: u32) -> Option<TripIdx> {
        self.schedule.earliest_trip(route, at.as_secs(), pos as usize)
    }

    fn get_arrival_time(&self, trip: TripIdx, pos: u32) -> SecondOfDay {
        SecondOfDay::from_secs(self.schedule.arrival(trip, pos as usize))
    }

    fn get_departure_time(&self, trip: TripIdx, pos: u32) -> SecondOfDay {
        let (departure, times) = self.schedule.times(trip, pos as usize);
        SecondOfDay::from_secs(departure + times.departure)
    }

    fn drop_off_allowed(&self, trip: TripIdx, pos: u32) -> bool {
        self.schedule.times(trip, pos as usize).1.can_alight
    }

    fn get_footpaths_from(&self, stop: StopIdx) -> &[StopIdx] {
        if self.walking_allowed.get() {
            &self.schedule.stop(stop).footpaths
        } else {
            &[]
        }
    }

    fn get_transfer_time(&self, from: StopIdx, to: StopIdx) -> Duration {
        self.schedule.walk(from, to).map_or(Duration::MAX, |w| w.0)
    }
}

/// The response being built; every leg carries the route's cost (totalRouteCost).
struct Plan {
    response: Response,
    cost: f64,
}

impl Plan {
    fn new(request: &Request, cost: f64) -> Self {
        let response = Response {
            request_id: request.request_id.clone(),
            ..Default::default()
        };
        Plan { response, cost }
    }

    fn walk(&mut self, departure: u32, seconds: f64, start_link: &str, end_link: &str, distance: f64) {
        self.leg(departure, seconds, start_link, end_link, distance, None);
    }

    fn leg(
        &mut self,
        departure: u32,
        seconds: f64,
        start_link: &str,
        end_link: &str,
        distance: f64,
        pt: Option<PtRouteDescription>,
    ) {
        let generic = GenericRoute {
            start_link: start_link.to_string(),
            end_link: end_link.to_string(),
            trav_time_ns: Some(seconds as u64 * NS),
            distance: Some(distance),
            veh_id: None,
        };
        let cost = AttributeValue {
            r#type: Some(attribute_value::Type::DoubleValue(self.cost)),
        };
        self.response.legs.push(Leg {
            mode: if pt.is_some() { "pt" } else { "walk" }.to_string(),
            routing_mode: "pt".to_string(),
            dep_time_ns: Some(departure as u64 * NS),
            trav_time_ns: Some(seconds as u64 * NS),
            attributes: HashMap::from([("totalRouteCost".to_string(), cost)]),
            route: Some(match pt {
                None => leg::Route::GenericRoute(generic),
                information => leg::Route::PtRoute(PtRoute {
                    delegate: Some(generic),
                    information,
                }),
            }),
        });
    }

    /// PopulationUtils.createStageActivityFromCoordLinkIdAndModePrefix
    fn interaction(&mut self, stop: &StopInfo) {
        self.response.activities.push(Activity {
            act_type: "pt interaction".to_string(),
            link_id: stop.link.clone(),
            coordinate: Some(Coordinate {
                x: stop.xy.0,
                y: stop.xy.1,
                z: None,
            }),
            max_dur_ns: Some(0),
            ..Default::default()
        });
    }
}

/// The coordinates of the request; protobuf-java reads a missing one as (0, 0).
fn coordinates(request: &Request) -> ((f64, f64), (f64, f64)) {
    let xy = |c: &Option<Coordinate>| c.as_ref().map_or((0.0, 0.0), |c| (c.x, c.y));
    (xy(&request.from), xy(&request.to))
}

/// The fewest boardings of any journey.
fn first_arrival(journeys: &[Journey]) -> Option<usize> {
    journeys.iter().map(|j| j.plan.len()).filter(|&n| n > 0).min()
}

/// SwissRailRaptorCore: travel time cost + transfer cost. A walk from the last stop
/// to another egress stop counts as a transfer.
fn cost(j: &Journey, departure: u32) -> f64 {
    let walks_to_egress = j.plan.last().map(|p| p.1) != Some(j.target);
    let transfers = j.plan.len() - 1 + usize::from(walks_to_egress);
    COST_PER_S * (j.arrival().as_secs() - departure) as f64 + TRANSFER_COST * transfers as f64
}

/// CoordUtils.calcEuclideanDistance (`hypot` rounds the last digit differently)
fn dist(a: (f64, f64), b: (f64, f64)) -> f64 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// DefaultRaptorStopFinder: ceil(beeline / speed)
fn walk_time(beeline: f64) -> Duration {
    Duration::from_secs((beeline / WALK_SPEED).ceil() as u32)
}

/// Java reports transfer distances rounded up to whole metres.
fn walk_distance(beeline: f64) -> f64 {
    (beeline * BEELINE_FACTOR).ceil()
}
