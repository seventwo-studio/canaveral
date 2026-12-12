`linux-wireguard.bin` contains the UDP payloads of frames 1–3 of Wireshark's
[WireGuard example capture](https://github.com/wireshark/wireshark/blob/master/test/captures/wireguard-ping-tcp.pcap).
The source capture has SHA-256
`936b0dd7a9c71aa4f07b6d147e63d408c5c1cc39f011cfe3c793b21d4a0b2e4a`.
The concatenated payloads are 148, 92 and 128 bytes. They carry a handshake
initiation, its response and the first encrypted transport packet respectively.
The transport receiver index belongs to the sender of the response.

The decryption test uses the static and ephemeral keys that Wireshark publishes
for this capture in its decryption test suite
([`test/suite_decryption.py`](https://github.com/wireshark/wireshark/blob/master/test/suite_decryption.py),
WireGuard section). They are public test keys, not secrets. With the
responder's static private key a `Wire` accepts the recorded Linux
initiation and answers it. GotaTun cannot take an injected ephemeral key, so
the test derives the transport keys independently (Noise IKpsk2 with BLAKE2s
and ChaCha20-Poly1305) from the published keys and decrypts the recorded
transport packet with them.
