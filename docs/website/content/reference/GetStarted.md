---
title: "Quick Start"
weight: 30
---

## Install NebulaStream

The recommended way to run NebulaStream is with [Docker](https://www.docker.com/get-started/).
A basic setup consists of two components: a [**NebulaStream worker**](), which executes the queries, and a [**NebulaStream client**](), which is used to submit queries to the worker.


### Run a NebulaStream Worker

Open a terminal and run the following Docker command to start a NebulaStream worker:

```bash
docker run -d --rm \
  --name worker \
  -v "$PWD/output:/output" \
  nebulastream/nes-worker:main \
  --grpc=0.0.0.0:8080
```

This command starts a NebulaStream worker in a Docker container and exposes its gRPC port on all network interfaces at `0.0.0.0:8080`.
Check with `docker ps` if the worker is running.

<details>
<summary>Expected Output</summary>

```bash
CONTAINER ID   IMAGE                      COMMAND                  CREATED              STATUS              PORTS     NAMES
522ba7470f73   nebulastream/nes-worker:main   "nes-single-node-wor…"   About a minute ago   Up About a minute             worker
```
Note that the container ID can be different.
</details>


### Run Your First Query

We will use the [NebulaStream CLI]() to submit a query to the running worker.
To do this, the CLI requires a [topology file](), which defines the query configuration and deployment topology.

Create a file called `topology.yaml` and paste the following content:

{{< codeblock title="topology.yaml" lang="bash" >}}
query: |
SELECT VALUE * UINT64(2) AS SCALED_VALUE
FROM GENERATOR_SOURCE
INTO RESULTS

sinks:
- name: RESULTS
host: localhost:8080
schema:
- name: SCALED_VALUE
type: UINT64
type: File
config:
output_format: CSV
file_path: /output/results.csv
append: false
parser_config:
quote_strings: false

logical:
- name: GENERATOR_SOURCE
schema:
- name: VALUE
type: UINT64

physical:
- logical: GENERATOR_SOURCE
host: localhost:8080
parser_config:
type: CSV
fieldDelimiter: ","
type: Generator
source_config:
generator_rate_type: FIXED
generator_rate_config: emit_rate 25
stop_generator_when_sequence_finishes: ALL
seed: 5
generator_schema: |
SEQUENCE UINT64 0 250 1

workers:
- host: localhost:8080
data_address: localhost:9090
max_operators: 10000
{{< /codeblock >}}

### What Does This Query Do?

This topology file describes a query to be executed on a single-node worker.
The query reads records from [GENERATOR_SOURCE](), uses the field VALUE, multiplies it by 2, and writes the result as a new field called SCALED_VALUE into RESULTS, which is `/output/results.csv`.

Check the [topology file format]() for further details on how to structure a topology file.

### Submit the Query

Run the query using the following command:

```bash
  docker run --rm \
    --network container:worker \
    -v "$PWD/topology.yaml:/catalog/topology.yaml:ro" \
    nebulastream/nes-cli:main \
    -t /catalog/topology.yaml start
```

If query registration is successful, CLI returns the [query ID]() and stops.

<details>
<summary>Example Output of a Query Submission</summary>

```bash
soaring_thoroughbred
```
</details>

### Check the output

After a few seconds, inspect the output:

```bash
head output/results.csv
```

The first rows should look like this:

```text
SCALED_VALUE:UINT64:NOT_NULLABLE
0
2
4
6
8
10
12
14
16
```

### What Happened?

We registered a query via `nes-cli`.
Generator source inside the NebulaStream worker started generating data and sent it to execution engine for processing.
Results were outputted to a CSV file after processing.

{{< mermaid >}}
flowchart LR
CLI["nes-cli"]

    subgraph WORKER["NES Worker"]
      direction LR
      SOURCE["Generator Source"] -->|Input Data| ENGINE["MAKE IT OPERATOR"]
    end

    CSV["CSV File"]

    CLI -->|Query Registration| ENGINE
    ENGINE -->|Output Data| CSV
{{< /mermaid >}}

### Stop the Worker

Then you can stop the worker with the following command:

```bash
docker stop worker
```

## Use Docker Compose

You can also use [Docker Compose](https://docs.docker.com/compose/install/) to orchestrate the setup.

First, create a `compose.yaml`:

{{< codeblock title="compose.yaml" lang="bash" >}}
services:
worker:
image: nebulastream/nes-worker:main
volumes:
- ./output:/output
command: ["--grpc=0.0.0.0:8080"]
tty: true
stdin_open: true

    nes-cli:
      image: nebulastream/nes-cli:main
      depends_on:
        - worker
      volumes:
        - .:/catalog
      entrypoint: ["/bin/sh", "-c"]
      command: ["tail -f /dev/null"]
{{</codeblock>}}

The compose file above keeps the `nes-cli` alive, so that we can check the query status, and also stop the query later.

### Create New Topology File

Create a new topology file by using the command below.
It uses the existing topology file to create a new one (`compose-topology.yaml`) by replacing the host address, so that the client can access the worker.

```bash
sed 's/localhost/worker/g' topology.yaml > compose-topology.yaml
```

### Run the Setup

Run the docker compose file using the following command:

```bash
docker compose up -d
```

This runs the worker and the nes-cli instances.

<details>
<summary>Expected Output</summary>

```bash
[+] up 3/3
 ✔ Network nes-first-query_default       Created
 ✔ Container nes-first-query-worker-1    Started
 ✔ Container nes-first-query-nes-cli-1   Started
```

</details>

<br>

Check that both containers are running:

```bash
docker compose ps
```

<details>
<summary>Expected Output</summary>

```bash
CONTAINER ID   IMAGE                       COMMAND                  CREATED         STATUS         PORTS     NAMES
5cf4354e7f2c   nebulastream/nes-cli:main   "/bin/sh -c 'tail -f…"   2 seconds ago   Up 2 seconds             nes-first-query-nes-cli-1
365d32e83391   nebulastream/nes-worker:main    "nes-single-node-wor…"   3 seconds ago   Up 2 seconds             nes-first-query-nes-worker-1
```

</details>



### Submit the Query

Run the following command to submit the query via `nes-cli`:

```bash
docker compose exec nes-cli nes-cli -t /catalog/compose-topology.yaml start
```

The command prints a query ID.
Seeing the query ID in the output means the query registration is successful, and the query is running.
Keep the query ID for status check or stopping the query later.

<details>
<summary>Example Output of a Query Submission</summary>

```bash
regal_hanoverian
```
</details>

### Check Status of the Query

If you kept the query ID, check its status by replacing it with the `<query-id>` below:

```bash
docker compose exec nes-cli nes-cli -t /catalog/compose-topology.yaml status <query-id>
```

This should return the status of the registered query.

<details>
<summary>Example Output of Query Status Check</summary>

```bash
EXPLAIN HERE
[
    {
        "query_id": "regal_hanoverian",
        "query_status": "Running",
        "running": {
            "formatted": "2026-07-31 13:32:34.339000",
            "since_epoch": 1785504754339000,
            "unit": "microseconds"
        },
        "started": {
            "formatted": "2026-07-31 13:32:34.293000",
            "since_epoch": 1785504754293000,
            "unit": "microseconds"
        }
    },
    {
        "local_query_id": "656d2d78-496d-4409-89c3-caa8789c9297",
        "query_id": "regal_hanoverian",
        "query_status": "Running",
        "running": {
            "formatted": "2026-07-31 13:32:34.339000",
            "since_epoch": 1785504754339000,
            "unit": "microseconds"
        },
        "started": {
            "formatted": "2026-07-31 13:32:34.293000",
            "since_epoch": 1785504754293000,
            "unit": "microseconds"
        },
        "worker": "worker:8080"
    }
]

```

</details>

### Stop the Query

Stop the query using `nes-cli`:

```bash
docker compose exec nes-cli nes-cli -t /catalog/compose-topology.yaml stop <query-id>
```

<details>
<summary>Example Output of a Query Stop Command</summary>

```bash
[
    {
        "query_id": "regal_hanoverian"
    }
]
```
</details>

<br>

And check the status again:

```bash
docker compose exec nes-cli nes-cli -t /catalog/compose-topology.yaml status <query-id>
```

This should return the status of the registered query as `Stopped`.

<details>
<summary>Expected Output</summary>

```bash
[
    {
        "query_id": "regal_hanoverian",
        "query_status": "Stopped",
        "running": {
            "formatted": "2026-07-31 13:32:34.339000",
            "since_epoch": 1785504754339000,
            "unit": "microseconds"
        },
        "started": {
            "formatted": "2026-07-31 13:32:34.293000",
            "since_epoch": 1785504754293000,
            "unit": "microseconds"
        },
        "stopped": {
            "formatted": "2026-07-31 13:32:44.557000",
            "since_epoch": 1785504764557000,
            "unit": "microseconds"
        }
    },
    {
        "local_query_id": "656d2d78-496d-4409-89c3-caa8789c9297",
        "query_id": "regal_hanoverian",
        "query_status": "Stopped",
        "running": {
            "formatted": "2026-07-31 13:32:34.339000",
            "since_epoch": 1785504754339000,
            "unit": "microseconds"
        },
        "started": {
            "formatted": "2026-07-31 13:32:34.293000",
            "since_epoch": 1785504754293000,
            "unit": "microseconds"
        },
        "stopped": {
            "formatted": "2026-07-31 13:32:44.557000",
            "since_epoch": 1785504764557000,
            "unit": "microseconds"
        },
        "worker": "worker:8080"
    }
]
```

</details>

### Stop Worker and CLI

You can stop everything by shutting down the Compose stack.

```bash
docker compose down
```
---
