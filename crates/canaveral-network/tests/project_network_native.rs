#[cfg(target_os = "linux")]
mod linux {
    use canaveral_network::*;

    mod routed {
        include!("project_network_native/routed.rs");
    }
    use sha2::{Digest, Sha256};
    use std::fs::File;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
    use std::num::NonZeroU64;
    use std::path::Path;
    use std::process::{Child, Command as Process, Output, Stdio};
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    const CASE: &str = "single_node_project_packets";
    const ROUTED_CASE: &str = "two_host_project_packets";
    const FIXTURE: &str = "CNV_NETWORK_FIXTURE";
    const DNS: u16 = 53;
    const UPSTREAM: u16 = 5354;
    const UDP: u16 = 17423;
    const PUBLIC: &str = "93.184.216.34";
    const CONTROL: &str = "93.184.216.36";
    const PRIVATE: &str = "172.20.0.4";

    fn n(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).unwrap()
    }

    fn ip(args: &[&str]) -> Output {
        let result = Process::new("/usr/sbin/ip").args(args).output().unwrap();
        assert!(
            result.status.success(),
            "ip {args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result
    }

    fn tracked_source(address: Ipv4Addr) -> bool {
        let result = Process::new("/usr/sbin/conntrack")
            .args(["-L", "-f", "ipv4", "--orig-src", &address.to_string()])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "conntrack: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        !result.stdout.is_empty()
    }

    fn host_veth_count() -> usize {
        let links = ip(&["-j", "link", "show", "type", "veth"]);
        serde_json::from_slice::<Vec<serde_json::Value>>(&links.stdout)
            .unwrap()
            .len()
    }

    struct Guest(&'static str);

    impl Guest {
        fn new(name: &'static str) -> Self {
            ip(&["netns", "add", name]);
            Self(name)
        }

        fn ns(&self) -> NetNamespace {
            NetNamespace::new(File::open(Path::new("/run/netns").join(self.0)).unwrap()).unwrap()
        }

        fn command(&self, executable: &Path) -> Process {
            let mut command = Process::new("/usr/sbin/ip");
            command.args(["netns", "exec", self.0]).arg(executable);
            command
        }

        fn interface(&self) -> (String, String) {
            let data = ip(&["-n", self.0, "-j", "link", "show"]);
            let links: Vec<serde_json::Value> = serde_json::from_slice(&data.stdout).unwrap();
            let link = links.iter().find(|link| link["ifname"] != "lo").unwrap();
            (
                link["ifname"].as_str().unwrap().into(),
                link["address"].as_str().unwrap().into(),
            )
        }

        fn ping(&self, address: impl ToString) -> bool {
            self.command(Path::new("/usr/bin/ping"))
                .args(["-n", "-c", "1", "-W", "1", &address.to_string()])
                .stdout(Stdio::null())
                .status()
                .unwrap()
                .success()
        }
    }

    impl Drop for Guest {
        fn drop(&mut self) {
            let _ = Process::new("/usr/sbin/ip")
                .args(["netns", "delete", self.0])
                .status();
        }
    }

    struct Lab {
        id: u64,
        driver: ProjectNetworks<Linux>,
        floors: AuthorityFloors,
    }

    impl Lab {
        fn run(&mut self, command: Command) -> Outcome {
            self.id += 1;
            self.driver
                .execute(n(self.id), command, None, &self.floors)
                .unwrap()
        }

        fn try_attach(&mut self, spec: AttachmentSpec, guest: &Guest) -> Outcome {
            self.id += 1;
            self.driver
                .execute(
                    n(self.id),
                    Command::Attach(spec),
                    Some(&guest.ns()),
                    &self.floors,
                )
                .unwrap()
        }

        fn attach(&mut self, spec: AttachmentSpec, guest: &Guest) -> (AttachmentHandle, Ipv4Addr) {
            let response = self.try_attach(spec, guest);
            let Outcome::Attached(handle, address) = response else {
                panic!("attachment: {response:?}")
            };
            (handle, address)
        }

        fn detach(&mut self, handle: AttachmentHandle) {
            assert_eq!(
                self.run(Command::Detach(
                    handle,
                    DetachProof {
                        retired: handle,
                        evidence: n(self.id + 1),
                    }
                )),
                Outcome::Detached
            );
        }

        fn dns(&mut self, guest: &Guest, gateway: Ipv4Addr, name: &str) -> String {
            self.query(guest, gateway, name, false)
        }

        /// Like `dns`, but the resolver is not polled until the query has
        /// been sent, so it queues behind whatever reached the socket first.
        fn dns_queued(&mut self, guest: &Guest, gateway: Ipv4Addr, name: &str) -> String {
            self.query(guest, gateway, name, true)
        }

        fn query(&mut self, guest: &Guest, gateway: Ipv4Addr, name: &str, queued: bool) -> String {
            let mode = if queued { "--dns-queued" } else { "--dns" };
            self.client(guest, &[mode, &gateway.to_string(), name], queued)
        }

        /// Runs a fixture client in `guest` while polling the resolver. A
        /// `queued` client prints `sent` before anything polls.
        fn client(&mut self, guest: &Guest, args: &[&str], queued: bool) -> String {
            let mut client = guest
                .command(&std::env::current_exe().unwrap())
                .args(args)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdout = BufReader::new(client.stdout.take().unwrap());
            if queued {
                let mut line = String::new();
                stdout.read_line(&mut line).unwrap();
                assert_eq!(line, "sent\n", "DNS client did not send");
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                self.driver.poll_dns(&self.floors).unwrap();
                if client.try_wait().unwrap().is_some() {
                    break;
                }
                if Instant::now() >= deadline {
                    let _ = client.kill();
                    let _ = client.wait();
                    panic!("DNS client timed out");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(client.wait().unwrap().success());
            let mut output = String::new();
            std::io::Read::read_to_string(&mut stdout, &mut output).unwrap();
            output.trim().into()
        }
    }

    fn dns_query(name: &str) -> Vec<u8> {
        let mut question = vec![0xde, 0xad, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            question.push(label.len().try_into().unwrap());
            question.extend_from_slice(label.as_bytes());
        }
        question.extend([0, 0, 1, 0, 1]);
        question
    }

    fn edns_query(name: &str) -> Vec<u8> {
        let mut question = dns_query(name);
        question[3] = 0x30;
        question[11] = 1;
        question.extend([0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 0]);
        question
    }

    fn dns_client(gateway: &str, name: &str, source: Option<&str>, queued: bool) {
        let question = edns_query(name);
        let question_length = dns_query(name).len();
        let socket = UdpSocket::bind((source.unwrap_or("0.0.0.0"), 0)).unwrap();
        socket.connect((gateway, DNS)).unwrap();
        socket.send(&question).unwrap();
        if queued {
            println!("sent");
        }
        if source.is_some() {
            return;
        }
        socket
            .set_read_timeout(Some(Duration::from_millis(1200)))
            .unwrap();
        let mut reply = [0; 512];
        let count = socket.recv(&mut reply).unwrap();
        assert!(count >= question_length);
        assert_eq!(reply[..2], question[..2]);
        if reply[6..8] == [0, 1] {
            println!(
                "{}",
                Ipv4Addr::new(
                    reply[count - 4],
                    reply[count - 3],
                    reply[count - 2],
                    reply[count - 1]
                )
            );
        } else {
            println!("rcode {}", reply[3] & 15);
        }
    }

    /// A container's start-up burst: `lookups` parallel queries sent back to
    /// back, then each again as a retry, before any reply is read. Prints
    /// how many replies arrived.
    fn dns_burst(gateway: &str, name: &str, lookups: &str) {
        let lookups: u8 = lookups.parse().unwrap();
        let socket = UdpSocket::bind(("0.0.0.0", 0)).unwrap();
        socket.connect((gateway, DNS)).unwrap();
        for _ in 0..2 {
            for id in 0..lookups {
                let mut question = dns_query(name);
                question[1] = id;
                socket.send(&question).unwrap();
            }
        }
        println!("sent");
        socket
            .set_read_timeout(Some(Duration::from_millis(1500)))
            .unwrap();
        let mut reply = [0; 512];
        let mut replies = 0;
        while replies < 2 * usize::from(lookups) {
            let count = socket.recv(&mut reply).unwrap();
            assert!(count > 12 && reply[0] == 0xde && reply[1] < lookups);
            replies += 1;
        }
        println!("{replies}");
    }

    /// Holds as many TCP connections to the resolver as the kernel admits
    /// from one source, checks the next is refused, then queries over both.
    fn dns_tcp_pair(gateway: &str, name: &str) {
        let address = SocketAddr::from((gateway.parse::<Ipv4Addr>().unwrap(), DNS));
        let mut streams: Vec<_> = (0..2)
            .map(|_| TcpStream::connect_timeout(&address, Duration::from_secs(1)).unwrap())
            .collect();
        // The kernel drops the third SYN; its first retransmission is a
        // second away, so the attempt times out.
        assert!(
            TcpStream::connect_timeout(&address, Duration::from_millis(300)).is_err(),
            "the kernel admitted a third TCP DNS connection"
        );
        for (index, stream) in streams.iter_mut().enumerate() {
            let mut question = dns_query(name);
            question[1] = u8::try_from(index).unwrap();
            let mut frame = u16::try_from(question.len())
                .unwrap()
                .to_be_bytes()
                .to_vec();
            frame.extend_from_slice(&question);
            stream.write_all(&frame).unwrap();
        }
        println!("sent");
        for (index, stream) in streams.iter_mut().enumerate() {
            stream
                .set_read_timeout(Some(Duration::from_millis(1500)))
                .unwrap();
            let mut header = [0; 2];
            stream.read_exact(&mut header).unwrap();
            let mut response = vec![0; usize::from(u16::from_be_bytes(header))];
            stream.read_exact(&mut response).unwrap();
            assert_eq!(response[..2], [0xde, u8::try_from(index).unwrap()]);
            assert_ne!(response[6..8], [0, 0], "no answer over TCP");
        }
        println!("served");
    }
    /// Sends `count` queries back to back from one source and exits without
    /// reading a reply.
    fn dns_flood(gateway: &str, name: &str, count: &str) {
        let question = dns_query(name);
        let socket = UdpSocket::bind(("0.0.0.0", 0)).unwrap();
        socket.connect((gateway, DNS)).unwrap();
        for _ in 0..count.parse::<usize>().unwrap() {
            socket.send(&question).unwrap();
        }
    }

    /// The per-source DNS query meter rules over every bridge table, and the
    /// packets they have dropped. nftables names a meter rule by its set
    /// statement on `@dns_queries`.
    fn dns_meter_drops() -> (usize, u64) {
        let output = Process::new("/usr/sbin/nft")
            .args(["-j", "list", "ruleset"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["nftables"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.get("rule"))
            .filter(|rule| {
                rule["chain"] == "input_guard"
                    && rule["expr"].as_array().is_some_and(|exprs| {
                        exprs.iter().any(|expr| {
                            expr["set"]["set"]
                                .as_str()
                                .is_some_and(|set| set.trim_start_matches('@') == "dns_queries")
                        })
                    })
            })
            .fold((0, 0), |(rules, packets), rule| {
                let dropped = rule["expr"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|expr| expr["counter"]["packets"].as_u64())
                    .sum::<u64>();
                (rules + 1, packets + dropped)
            })
    }

    fn nft(args: &[&str]) -> Output {
        let result = Process::new("/usr/sbin/nft").args(args).output().unwrap();
        assert!(
            result.status.success(),
            "nft {args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result
    }

    fn ruleset() -> Vec<serde_json::Value> {
        let output = nft(&["-j", "list", "ruleset"]);
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["nftables"].as_array().unwrap().clone()
    }

    fn matches(rule: &serde_json::Value, test: impl Fn(&serde_json::Value) -> bool) -> bool {
        rule["expr"]
            .as_array()
            .is_some_and(|exprs| exprs.iter().any(|expr| test(&expr["match"])))
    }

    /// The bridge table whose DNS guard serves `gateway`.
    fn dns_table(gateway: Ipv4Addr) -> String {
        let gateway = gateway.to_string();
        ruleset()
            .iter()
            .filter_map(|item| item.get("rule"))
            .find(|rule| {
                rule["chain"] == "input_guard" && matches(rule, |m| m["right"] == gateway.as_str())
            })
            .and_then(|rule| rule["table"].as_str())
            .unwrap()
            .to_owned()
    }

    /// Packets the rule after the query meter refused because their source
    /// was not in the set.
    fn full_set_refusals(table: &str) -> u64 {
        ruleset()
            .iter()
            .filter_map(|item| item.get("rule"))
            .filter(|rule| {
                rule["table"] == table
                    && rule["chain"] == "input_guard"
                    && matches(rule, |m| m["op"] == "!=" && m["right"] == "@dns_queries")
            })
            .flat_map(|rule| rule["expr"].as_array().unwrap().clone())
            .filter_map(|expr| expr["counter"]["packets"].as_u64())
            .sum()
    }

    /// Fills a dynamic set to its size with addresses no guest uses.
    fn fill_set(table: &str, set: &str) {
        let json: serde_json::Value =
            serde_json::from_slice(&nft(&["-j", "list", "set", "inet", table, set]).stdout)
                .unwrap();
        let description = json["nftables"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|item| item.get("set"))
            .unwrap();
        let size = description["size"].as_u64().unwrap();
        let held = description["elem"].as_array().map_or(0, Vec::len) as u64;
        let first = u32::from(Ipv4Addr::new(198, 51, 100, 0));
        let elements = (0..size - held)
            .map(|offset| Ipv4Addr::from(first + u32::try_from(offset).unwrap()).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        nft(&[
            "add",
            "element",
            "inet",
            table,
            set,
            &format!("{{ {elements} }}"),
        ]);
        assert!(
            Process::new("/usr/sbin/nft")
                .args(["add", "element", "inet", table, set, "{ 203.0.113.1 }"])
                .output()
                .unwrap()
                .status
                .code()
                != Some(0),
            "{set} is not full"
        );
    }
    fn listener(guest: Option<&Guest>, mode: &str, address: IpAddr) -> Child {
        let here = std::env::current_exe().unwrap();
        let mut command = guest.map_or_else(|| Process::new(&here), |guest| guest.command(&here));
        let mut child = command
            .args([mode, &address.to_string()])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        child
    }

    fn listen(guest: Option<&Guest>, address: IpAddr) -> Child {
        listener(guest, "--listen", address)
    }

    fn upstream_client(address: &str) {
        let socket = UdpSocket::bind((address, UPSTREAM)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        println!("ready");
        let mut packet = [0; 512];
        let (count, source) = socket.recv_from(&mut packet).unwrap();
        assert_eq!(&packet[..count], edns_query("external.invalid"));
        let mut response = dns_query("external.invalid");
        response[2] = 0x81;
        response[7] = 1;
        response.extend([0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4, 192, 0, 2, 1]);
        socket.send_to(&response, source).unwrap();
    }

    fn listen_client(address: &str) {
        let address: IpAddr = address.parse().unwrap();
        let socket = UdpSocket::bind(SocketAddr::new(address, UDP)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(900)))
            .unwrap();
        println!("ready");
        let mut packet = [0; 32];
        if socket
            .recv(&mut packet)
            .is_ok_and(|n| &packet[..n] == b"owned-fixture")
        {
            std::process::exit(42);
        }
    }

    fn send(guest: &Guest, source: IpAddr, destination: IpAddr) {
        let output = guest
            .command(&std::env::current_exe().unwrap())
            .args(["--send", &source.to_string(), &destination.to_string()])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "send: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn send_client(source: &str, destination: &str) {
        let socket = UdpSocket::bind(SocketAddr::new(source.parse().unwrap(), 0)).unwrap();
        socket
            .send_to(
                b"owned-fixture",
                SocketAddr::new(destination.parse().unwrap(), UDP),
            )
            .unwrap();
    }

    fn arp_probe(sender: &Guest, receiver: &Guest, forged: Ipv4Addr, target: Ipv4Addr) {
        let (source_link, _) = sender.interface();
        let (target_link, _) = receiver.interface();
        let filter = format!("arp and src host {forged}");
        let mut capture = receiver
            .command(Path::new("/usr/bin/timeout"))
            .args([
                "2",
                "/usr/bin/tcpdump",
                "-n",
                "-i",
                &target_link,
                "-c",
                "1",
                &filter,
            ])
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(capture.stderr.take().unwrap());
        let mut ready = String::new();
        while !ready.contains("listening on") {
            ready.clear();
            assert_ne!(
                stderr.read_line(&mut ready).unwrap(),
                0,
                "tcpdump readiness"
            );
        }
        let query = sender
            .command(Path::new("/usr/bin/arping"))
            .args([
                "-I",
                &source_link,
                "-s",
                &forged.to_string(),
                "-c",
                "1",
                "-w",
                "1",
                &target.to_string(),
            ])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&query.stdout).contains("Sent 1 probe"),
            "ARP probe failed to send: {}",
            String::from_utf8_lossy(&query.stderr)
        );
        assert_eq!(
            capture.wait().unwrap().code(),
            Some(124),
            "forged ARP reached peer"
        );
    }

    fn network(number: u128) -> Network {
        Network {
            project: Uuid::from_u128(number).try_into().unwrap(),
            generation: n(1),
        }
    }

    fn attachment(network: Network, number: u128, name: &str, egress: Egress) -> AttachmentSpec {
        AttachmentSpec {
            network,
            attachment: Uuid::from_u128(number).try_into().unwrap(),
            assignment: Uuid::from_u128(number + 100).try_into().unwrap(),
            service: name.to_owned().try_into().unwrap(),
            replica: format!("{name}-01").try_into().unwrap(),
            egress,
            deadline: None,
        }
    }

    fn tool(path: &str) -> Tool {
        let path = Path::new(path).canonicalize().unwrap();
        let digest = Sha256::digest(std::fs::read(&path).unwrap()).into();
        Tool::new(path, digest).unwrap()
    }

    fn probe(lab: &mut Lab, network: Network) -> Subnet {
        let response = lab.run(Command::Ensure(network));
        let Outcome::Ensured(subnet) = response else {
            panic!("ensure: {response:?}")
        };
        subnet
    }

    fn open_lab(uplink: Option<&str>) -> (tempfile::TempDir, Lab) {
        let linux = Linux::new(LinuxConfig {
            ip: tool("/usr/sbin/ip"),
            nft: tool("/usr/sbin/nft"),
            nsenter: tool("/usr/bin/nsenter"),
            conntrack: tool("/usr/sbin/conntrack"),
            uplink: uplink.map(str::to_owned),
            denied: vec![CONTROL.parse().unwrap()],
            upstream: Some(SocketAddrV4::new(PUBLIC.parse().unwrap(), UPSTREAM)),
            dns_port: DNS,
        })
        .unwrap();
        let journal = tempfile::tempdir().unwrap();
        std::fs::set_permissions(
            journal.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let floors = AuthorityFloors::new(
            None,
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let lab = Lab {
            id: 0,
            driver: ProjectNetworks::open(
                &journal.path().canonicalize().unwrap(),
                Range {
                    base: Ipv4Addr::new(10, 161, 0, 0),
                    prefix: 24,
                    project_prefix: 27,
                },
                &floors,
                linux,
            )
            .unwrap(),
            floors,
        };
        (journal, lab)
    }

    fn preflight() {
        let (_journal, mut lab) = open_lab(None);
        let network = network(3);
        ip(&["route", "add", "10.161.0.0/25", "dev", "wanlab"]);
        lab.id += 1;
        assert!(matches!(
            lab.driver
                .execute(n(lab.id), Command::Ensure(network), None, &lab.floors),
            Err(Error::InvalidRange)
        ));
        ip(&["route", "del", "10.161.0.0/25", "dev", "wanlab"]);
        println!("native packet proof: overlapping host route rejected before bridge creation");
        probe(&mut lab, network);
        println!(
            "native packet proof: first Ensure read back a labeled bridge and both nft tables"
        );
        let guest = Guest::new("fixture-preflight");
        assert_eq!(
            lab.try_attach(
                attachment(network, 21, "candidate", Egress::Outbound),
                &guest
            ),
            Outcome::Refused(Refusal::InvalidTarget)
        );
        let mut request = attachment(network, 21, "candidate", Egress::None);
        let now = lab.driver.clock().unwrap();
        request.deadline = Some(Deadline {
            millis: n(now.millis.get() + 3_900),
            ..now
        });
        assert_eq!(
            lab.try_attach(request.clone(), &guest),
            Outcome::Refused(Refusal::Expired)
        );
        request.deadline = None;
        ip(&["-n", guest.0, "link", "add", "busy", "type", "dummy"]);
        assert_eq!(
            lab.try_attach(request.clone(), &guest),
            Outcome::Refused(Refusal::InvalidTarget)
        );
        ip(&["-n", guest.0, "link", "delete", "busy"]);
        let (handle, _) = lab.attach(request, &guest);
        lab.detach(handle);
        assert_eq!(lab.run(Command::Remove(network)), Outcome::Removed);
        println!("native packet proof: uplink, namespace and deadline preflight before dispatch");
    }

    fn run() {
        for path in ["/proc/self/ns/net", "/proc/self/ns/mnt", "/dev/null"] {
            assert!(matches!(
                NetNamespace::new(File::open(path).unwrap()),
                Err(Error::Engine)
            ));
        }
        let gateway = Guest::new("fixture-wan");
        ip(&["link", "set", "lo", "up"]);
        ip(&[
            "link", "add", "wanlab", "type", "veth", "peer", "name", "wanpeer",
        ]);
        ip(&["link", "set", "wanpeer", "netns", gateway.0]);
        ip(&["addr", "add", "93.184.216.33/29", "dev", "wanlab"]);
        ip(&["link", "set", "wanlab", "up"]);
        for address in [
            format!("{PUBLIC}/29"),
            format!("{PRIVATE}/32"),
            format!("{CONTROL}/32"),
        ] {
            ip(&["-n", gateway.0, "addr", "add", &address, "dev", "wanpeer"]);
        }
        ip(&["-n", gateway.0, "link", "set", "wanpeer", "up"]);
        ip(&["route", "add", &format!("{PRIVATE}/32"), "dev", "wanlab"]);

        preflight();
        let (_journal, mut lab) = open_lab(Some("wanlab"));
        let a = network(1);
        let b = network(2);
        let a_net = probe(&mut lab, a);
        let b_net = probe(&mut lab, b);
        let client = Guest::new("fixture-client");
        let a_web = Guest::new("fixture-a-web");
        let b_web = Guest::new("fixture-b-web");
        let (client_handle, client_addr) =
            lab.attach(attachment(a, 11, "client", Egress::Outbound), &client);
        let (a_handle, a_addr) = lab.attach(attachment(a, 12, "web", Egress::None), &a_web);
        let (b_handle, b_addr) = lab.attach(attachment(b, 13, "web", Egress::None), &b_web);
        assert!(
            a_web.ping(Ipv4Addr::LOCALHOST),
            "attach must bring guest loopback up"
        );
        assert!(a_web.ping(a_addr), "local delivery to the attached address");
        assert_eq!(lab.run(Command::Ready(a_handle, true)), Outcome::Updated);
        assert_eq!(lab.run(Command::Ready(b_handle, true)), Outcome::Updated);

        let resolved = lab.dns(&client, a_net.gateway(), "web.cnv");
        assert_eq!(resolved, a_addr.to_string());
        assert!(client.ping(resolved));
        assert_eq!(
            lab.dns(&b_web, b_net.gateway(), "web.cnv"),
            b_addr.to_string()
        );
        println!(
            "native packet proof: same-project DNS and reachability with identical service names"
        );
        assert_eq!(
            lab.dns(&b_web, b_net.gateway(), "external.invalid"),
            "rcode 5"
        );
        // A second member of b floods its resolver. Its address has never
        // queried, so its meter starts from a full bucket. Unmetered, the
        // flood fills the shared receive queue and the other member's
        // query, sent behind it before anything polls, is lost.
        let b_peer = Guest::new("fixture-b-peer");
        let (peer_handle, _) = lab.attach(attachment(b, 18, "peer", Egress::None), &b_peer);
        assert_eq!(lab.run(Command::Ready(peer_handle, true)), Outcome::Updated);
        let (rules, before) = dns_meter_drops();
        assert_eq!(rules, 2, "one query meter rule per bridge");
        const FLOOD: u64 = 2000;
        let flood = b_peer
            .command(&std::env::current_exe().unwrap())
            .args([
                "--dns-flood",
                &b_net.gateway().to_string(),
                "web.cnv",
                &FLOOD.to_string(),
            ])
            .status()
            .unwrap();
        assert!(flood.success());
        // The bucket passes its burst and refills at 32 a second; the
        // flood takes milliseconds. Softirq delivery can trail the sender,
        // so the counter is polled for a bounded time.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut dropped = dns_meter_drops().1 - before;
        while dropped < FLOOD - 96 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            dropped = dns_meter_drops().1 - before;
        }
        assert!(
            (FLOOD - 96..=FLOOD - 32).contains(&dropped),
            "per-source DNS meter dropped {dropped} of {FLOOD}"
        );
        assert_eq!(
            lab.dns_queued(&b_web, b_net.gateway(), "web.cnv"),
            b_addr.to_string(),
            "a flood from one member starved another on the same bridge"
        );
        lab.detach(peer_handle);
        drop(b_peer);
        println!(
            "native packet proof: per-source DNS meter keeps a flood from starving its bridge"
        );
        // A container starting up sends parallel lookups and retries them
        // before any reply arrives. Its fresh meter admits the whole burst,
        // over UDP, and every TCP connection the kernel admits is served.
        let b_burst = Guest::new("fixture-b-burst");
        let (burst_handle, _) = lab.attach(attachment(b, 31, "burst", Egress::None), &b_burst);
        assert_eq!(
            lab.run(Command::Ready(burst_handle, true)),
            Outcome::Updated
        );
        let gateway_b = b_net.gateway().to_string();
        let before = dns_meter_drops().1;
        assert_eq!(
            lab.client(
                &b_burst,
                &["--dns-burst", &gateway_b, "web.cnv", "12"],
                true
            ),
            "24"
        );
        assert_eq!(
            dns_meter_drops().1,
            before,
            "the DNS meter dropped part of a start-up burst"
        );
        println!("native packet proof: a same-bridge start-up burst passes the DNS meter");
        assert_eq!(
            lab.client(&b_burst, &["--dns-tcp-pair", &gateway_b, "web.cnv"], true),
            "served"
        );
        println!(
            "native packet proof: the resolver serves every TCP DNS connection the kernel admits"
        );
        lab.detach(burst_handle);
        drop(b_burst);

        // A full meter set makes the kernel skip the metering rule. The rule
        // after it refuses a source the set does not hold.
        let b_full = Guest::new("fixture-b-full");
        let (full_handle, _) = lab.attach(attachment(b, 32, "full", Egress::None), &b_full);
        assert_eq!(lab.run(Command::Ready(full_handle, true)), Outcome::Updated);
        let table = dns_table(b_net.gateway());
        fill_set(&table, "dns_queries");
        let refused = full_set_refusals(&table);
        let sent = b_full
            .command(&std::env::current_exe().unwrap())
            .args(["--dns-flood", &gateway_b, "web.cnv", "1"])
            .status()
            .unwrap();
        assert!(sent.success());
        let deadline = Instant::now() + Duration::from_secs(2);
        while full_set_refusals(&table) == refused {
            assert_eq!(
                lab.driver.poll_dns(&lab.floors).unwrap(),
                0,
                "full DNS set admitted a query"
            );
            assert!(
                Instant::now() < deadline,
                "full DNS set did not refuse the query"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(lab.driver.poll_dns(&lab.floors).unwrap(), 0);
        nft(&["flush", "set", "inet", &table, "dns_queries"]);
        assert_eq!(
            lab.dns(&b_full, b_net.gateway(), "web.cnv"),
            b_addr.to_string()
        );
        lab.detach(full_handle);
        drop(b_full);
        println!("native packet proof: a full DNS meter set refuses new sources");
        let mut upstream = listener(Some(&gateway), "--upstream", PUBLIC.parse().unwrap());
        assert_eq!(
            lab.dns(&client, a_net.gateway(), "external.invalid"),
            "192.0.2.1"
        );
        assert!(upstream.wait().unwrap().success());
        ip(&[
            "-n",
            gateway.0,
            "route",
            "add",
            &format!("{}/32", a_net.gateway()),
            "via",
            "93.184.216.33",
        ]);
        ip(&[
            "-n",
            gateway.0,
            "addr",
            "add",
            &format!("{client_addr}/32"),
            "dev",
            "wanpeer",
        ]);
        let attempt = gateway
            .command(&std::env::current_exe().unwrap())
            .args([
                "--dns-from",
                &a_net.gateway().to_string(),
                "web.cnv",
                &client_addr.to_string(),
            ])
            .status()
            .unwrap();
        assert!(attempt.success());
        let until = Instant::now() + Duration::from_millis(100);
        while Instant::now() < until {
            assert_eq!(
                lab.driver.poll_dns(&lab.floors).unwrap(),
                0,
                "DNS accepted a WAN packet"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        ip(&[
            "-n",
            gateway.0,
            "addr",
            "del",
            &format!("{client_addr}/32"),
            "dev",
            "wanpeer",
        ]);
        println!(
            "native packet proof: DNS forwarding requires outbound authority and local ingress"
        );
        assert!(!client.ping(b_addr));
        println!("native packet proof: cross-project forwarding dropped");
        for namespace in [None, Some(client.0), Some(a_web.0), Some(b_web.0)] {
            routed::assert_ipv4_only(namespace);
        }
        println!("native packet proof: local project links carry no IPv6 addresses");
        assert!(!client.ping(a_net.gateway()));
        let mut listener = listen(None, a_net.gateway().into());
        send(&client, client_addr.into(), a_net.gateway().into());
        assert_eq!(listener.wait().unwrap().code(), Some(0));
        println!("native packet proof: node and control listener unreachable");

        let spoof = Ipv4Addr::from(u32::from(a_net.base) + 10);
        let (client_link, client_mac) = client.interface();
        let (peer_link, peer_mac) = a_web.interface();
        ip(&[
            "-n",
            client.0,
            "addr",
            "add",
            &format!("{spoof}/32"),
            "dev",
            &client_link,
        ]);
        ip(&[
            "-n",
            client.0,
            "neigh",
            "replace",
            &a_addr.to_string(),
            "lladdr",
            &peer_mac,
            "nud",
            "permanent",
            "dev",
            &client_link,
        ]);
        let mut listener = listen(Some(&a_web), a_addr.into());
        send(&client, client_addr.into(), a_addr.into());
        assert_eq!(
            listener.wait().unwrap().code(),
            Some(42),
            "UDP positive control"
        );
        let mut listener = listen(Some(&a_web), a_addr.into());
        send(&client, spoof.into(), a_addr.into());
        assert_eq!(
            listener.wait().unwrap().code(),
            Some(0),
            "IPv4 spoof reached peer"
        );
        arp_probe(&client, &a_web, spoof, a_addr);
        ip(&[
            "-n",
            client.0,
            "-6",
            "addr",
            "add",
            "fd11::2/64",
            "dev",
            &client_link,
            "nodad",
        ]);
        ip(&[
            "-n",
            a_web.0,
            "-6",
            "addr",
            "add",
            "fd11::3/64",
            "dev",
            &peer_link,
            "nodad",
        ]);
        ip(&[
            "-n",
            client.0,
            "-6",
            "neigh",
            "replace",
            "fd11::3",
            "lladdr",
            &peer_mac,
            "nud",
            "permanent",
            "dev",
            &client_link,
        ]);
        ip(&[
            "-n",
            a_web.0,
            "-6",
            "neigh",
            "replace",
            "fd11::2",
            "lladdr",
            &client_mac,
            "nud",
            "permanent",
            "dev",
            &peer_link,
        ]);
        let mut listener = listen(Some(&a_web), "fd11::3".parse().unwrap());
        send(
            &client,
            "fd11::2".parse().unwrap(),
            "fd11::3".parse().unwrap(),
        );
        assert_eq!(
            listener.wait().unwrap().code(),
            Some(0),
            "IPv6 frame reached peer"
        );
        println!("native packet proof: IPv4 source, IPv6 and ARP spoofing dropped");

        assert!(client.ping(PUBLIC));
        assert!(!client.ping(PRIVATE));
        assert!(!client.ping(CONTROL));
        let (b_link, _) = b_web.interface();
        ip(&[
            "-n",
            b_web.0,
            "route",
            "add",
            "default",
            "via",
            &b_net.gateway().to_string(),
            "dev",
            &b_link,
        ]);
        assert!(!b_web.ping(PUBLIC));
        println!(
            "native packet proof: opt-in external egress excludes private and control addresses"
        );

        assert_eq!(lab.run(Command::Ready(a_handle, false)), Outcome::Updated);
        assert_eq!(lab.dns(&client, a_net.gateway(), "web.cnv"), "rcode 3");
        println!("native packet proof: not-ready endpoint withdrawn from DNS");

        let timed = Guest::new("fixture-timed");
        let mut spec = attachment(a, 14, "timed", Egress::None);
        let clock = lab.driver.clock().unwrap();
        let initial = Deadline {
            millis: n(clock.millis.get() + 8_000),
            ..clock
        };
        spec.deadline = Some(initial);
        let (timed_handle, timed_addr) = lab.attach(spec, &timed);
        assert!(client.ping(timed_addr));
        let renewed = Deadline {
            millis: n(initial.millis.get() + 6_000),
            ..initial
        };
        assert_eq!(
            lab.driver
                .renew_deadline(timed_handle, initial, renewed, &lab.floors)
                .unwrap(),
            Outcome::Updated
        );
        let now = lab.driver.clock().unwrap();
        std::thread::sleep(Duration::from_millis(
            initial.millis.get().saturating_sub(now.millis.get()) + 100,
        ));
        assert!(lab.driver.clock().unwrap().millis > initial.millis);
        assert!(
            client.ping(timed_addr),
            "renewed nft rules must forward past the first cutoff"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while client.ping(timed_addr) {
            assert!(Instant::now() < deadline, "timed endpoint kept forwarding");
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(!timed.ping(client_addr));
        println!("native packet proof: local deadline fenced ingress and egress with the controller idle");

        assert_eq!(lab.run(Command::Ready(a_handle, true)), Outcome::Updated);
        assert_eq!(
            lab.dns(&client, a_net.gateway(), "web.cnv"),
            a_addr.to_string()
        );
        let before_exit = host_veth_count();
        drop(a_web);
        assert!(!Path::new("/run/netns/fixture-a-web").exists());
        let deadline = Instant::now() + Duration::from_secs(2);
        while host_veth_count() != before_exit - 1 {
            assert!(
                Instant::now() < deadline,
                "guest exit did not remove the veth"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            lab.run(Command::Ready(client_handle, true)),
            Outcome::Updated
        );
        let late_guest = Guest::new("fixture-after-exit");
        let (late_handle, late_address) =
            lab.attach(attachment(a, 17, "late", Egress::None), &late_guest);
        assert_ne!(
            late_address, a_addr,
            "the departed port's address is still reserved"
        );
        assert_eq!(
            lab.dns(&late_guest, a_net.gateway(), "client.cnv"),
            client_addr.to_string()
        );
        println!("native packet proof: same-project Ready and Attach after another veth vanished");
        lab.detach(a_handle);
        lab.detach(late_handle);
        assert_eq!(lab.dns(&client, a_net.gateway(), "web.cnv"), "rcode 3");
        println!("native packet proof: port-53 EDNS and detach after guest namespace disappears");

        assert!(client.ping(PUBLIC));
        assert!(tracked_source(client_addr), "positive conntrack control");
        lab.detach(client_handle);
        assert!(
            !tracked_source(client_addr),
            "detach left prior conntrack state"
        );
        let replacement = Guest::new("fixture-replacement");
        let (replacement_handle, reused) = lab.attach(
            attachment(a, 15, "replacement", Egress::Outbound),
            &replacement,
        );
        assert_eq!(reused, client_addr);
        assert!(
            !tracked_source(reused),
            "address reuse inherited conntrack state"
        );
        for handle in [timed_handle, replacement_handle, b_handle] {
            lab.detach(handle);
        }
        println!("native packet proof: conntrack drained before address reuse");
        assert_eq!(lab.run(Command::Remove(a)), Outcome::Removed);
        assert_eq!(lab.run(Command::Remove(b)), Outcome::Removed);

        let lost = network(4);
        probe(&mut lab, lost);
        let lost_guest = Guest::new("fixture-lost");
        let request = attachment(lost, 16, "lost", Egress::Outbound);
        let (_, lost_address) = lab.attach(request.clone(), &lost_guest);
        assert!(lost_guest.ping(PUBLIC));
        assert!(tracked_source(lost_address));
        let before_exit = host_veth_count();
        drop(lost_guest);
        let deadline = Instant::now() + Duration::from_secs(2);
        while host_veth_count() != before_exit - 1 {
            assert!(
                Instant::now() < deadline,
                "guest exit did not remove the veth"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let bridges = ip(&["-j", "link", "show", "type", "bridge"]);
        let bridges: Vec<serde_json::Value> = serde_json::from_slice(&bridges.stdout).unwrap();
        assert_eq!(bridges.len(), 1);
        ip(&[
            "link",
            "delete",
            "dev",
            bridges[0]["ifname"].as_str().unwrap(),
        ]);
        assert_eq!(lab.run(Command::Recover), Outcome::Observed(vec![]));
        assert!(!tracked_source(lost_address));
        let next = Network {
            generation: n(2),
            ..lost
        };
        probe(&mut lab, next);
        let replacement = Guest::new("fixture-lost-replacement");
        assert_eq!(
            lab.try_attach(
                AttachmentSpec {
                    network: next,
                    ..request
                },
                &replacement
            ),
            Outcome::Refused(Refusal::Retired)
        );
        assert_eq!(lab.run(Command::Remove(next)), Outcome::Removed);
        println!("native packet proof: missing kernel generation retired and capacity recovered");
        let links = ip(&["-j", "link", "show"]);
        let links = String::from_utf8(links.stdout).unwrap();
        assert!(!links.contains("\"ifname\":\"cb") && !links.contains("\"ifname\":\"cv"));
        let rules = Process::new("/usr/sbin/nft")
            .args(["list", "ruleset"])
            .output()
            .unwrap();
        assert!(rules.status.success() && rules.stdout.is_empty());
        println!("native packet proof: owned bridge, veth and nftables teardown");
    }

    pub fn main() {
        let args: Vec<_> = std::env::args().skip(1).collect();
        if args.iter().any(|arg| arg == "--list") {
            println!("{CASE}: test");
            println!("{ROUTED_CASE}: test");
            return;
        }
        if std::env::var_os(FIXTURE).is_none() {
            eprintln!("native project-network fixture requires {FIXTURE}");
            std::process::exit(2);
        }
        match args.as_slice() {
            [mode, gateway, name] if mode == "--dns" => dns_client(gateway, name, None, false),
            [mode, gateway, name] if mode == "--dns-queued" => {
                dns_client(gateway, name, None, true)
            }
            [mode, gateway, name, count] if mode == "--dns-flood" => {
                dns_flood(gateway, name, count)
            }
            [mode, gateway, name, lookups] if mode == "--dns-burst" => {
                dns_burst(gateway, name, lookups)
            }
            [mode, gateway, name] if mode == "--dns-tcp-pair" => dns_tcp_pair(gateway, name),
            [mode, gateway, name, source] if mode == "--dns-from" => {
                dns_client(gateway, name, Some(source), false)
            }
            [mode, address] if mode == "--listen" => listen_client(address),
            [mode, address] if mode == "--listen-routed-tcp" => routed::listen_tcp(address),
            [mode, address] if mode == "--try-routed-tcp" => routed::try_tcp(address),
            [mode, underlay] if mode == "--mesh-route-check" => routed::mesh_route_check(underlay),
            [mode, gateway, name] if mode == "--routed-tcp-dns" => routed::tcp_dns(gateway, name),
            [mode, address] if mode == "--upstream" => upstream_client(address),
            [mode, source, destination] if mode == "--send" => send_client(source, destination),
            [mode] if mode == "--privileged" => {
                run();
                routed::run();
            }
            [] => {
                let status = Process::new("sudo").args([
                    "-n", "unshare", "--mount", "--net", "--fork", "--kill-child",
                    "bash", "-ec",
                    "mount --make-rprivate /; mkdir -p /run/netns; mount -t tmpfs tmpfs /run/netns; sysctl -qw net.ipv4.ip_forward=1 net.ipv4.conf.default.rp_filter=0 net.ipv4.conf.all.rp_filter=0; if test -f /proc/sys/net/bridge/bridge-nf-call-iptables; then sysctl -qw net.bridge.bridge-nf-call-iptables=0; fi; export CNV_NETWORK_FIXTURE=1; exec \"$1\" --privileged",
                    "fixture",
                ]).arg(std::env::current_exe().unwrap()).status().unwrap();
                assert!(status.success(), "namespace fixture failed: {status}");
            }
            _ => panic!("invalid fixture arguments"),
        }
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    linux::main();
}
