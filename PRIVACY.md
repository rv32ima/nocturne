# Nocturne Privacy Policy

Nocturne and Nocturne Brain are personal, self-hosted, open-source software (GPL-3.0-only) designed to run exclusively on the user's own local hardware (Eight Sleep Pod 4 hub and private LAN/Tailscale companion host).

## Data Accessed

When explicitly authorized by the user via Google OAuth 2.0, Nocturne Brain requests read-only access to:
- Sleep stages and sleep intervals (`googlehealth.sleep.readonly`)
- Heart rate and cardiorespiratory measurements (`googlehealth.health_metrics_and_measurements.readonly`)
- Daily physical activity and workout sessions (`googlehealth.activity_and_fitness.readonly`)

## How Data Is Used & Stored

- All fetched data is stored strictly on the user's private self-hosted machine in local JSON files protected by filesystem permissions (`0600`).
- Data is used solely to calibrate local biometric DSP algorithms, train local sleep-stage models, and adapt local mattress temperature schedules (e.g., cooler recovery temperatures after workouts).
- Nocturne never transmits, sells, shares, or exposes Google user data to any third party, analytics service, or external cloud server.

## Revoking Access & Deleting Data

The user may revoke access at any time from their Google Account permissions page and delete the local `google_health_token.json` and `health-*.json` files on their companion host.
