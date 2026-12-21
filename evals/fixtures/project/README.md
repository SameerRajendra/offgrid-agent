# Weatherly

Weatherly is a small service that collects readings from garden sensors.

## Running

Start it with `python -m weatherly`. The service listens on port 8080 and stores readings in `data/`.

## Notes

Sensors send a reading every 5 minutes. The server will recieve and store each one.
