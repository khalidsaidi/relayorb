# RelayOrb on Google Cloud Run, with its records in Cloud SQL for PostgreSQL.

terraform {
  required_version = ">= 1.5"
  required_providers {
    google = {
      source  = "hashicorp/google"
      version = ">= 6.0"
    }
    random = {
      source  = "hashicorp/random"
      version = ">= 3.5"
    }
  }
}

data "google_project" "this" {
  project_id = var.project
}

locals {
  # Cloud SQL's socket goes into the address as a host. The password has only letters and digits.
  database_url = "postgres://relayorb:${random_password.database.result}@/relayorb?host=/cloudsql/${google_sql_database_instance.this.connection_name}"

  config = merge({ admin_key_env = "RELAYORB_ADMIN_KEY" }, var.config)

  own_secrets = {
    RELAYORB_DB        = google_secret_manager_secret.database.secret_id
    RELAYORB_ADMIN_KEY = google_secret_manager_secret.admin.secret_id
  }
  secrets = merge(local.own_secrets, var.secrets)
}

resource "google_project_service" "needed" {
  for_each           = toset(concat(["run", "sqladmin", "secretmanager"], var.vertex ? ["aiplatform"] : []))
  project            = var.project
  service            = "${each.key}.googleapis.com"
  disable_on_destroy = false
}

# The account that the gateway runs as. It can read its secrets, reach its database and use
# models on Vertex AI.
resource "google_service_account" "this" {
  project      = var.project
  account_id   = var.name
  display_name = "RelayOrb gateway"
}

resource "google_project_iam_member" "this" {
  for_each = toset(var.vertex ? ["roles/cloudsql.client", "roles/aiplatform.user"] : ["roles/cloudsql.client"])
  project  = var.project
  role     = each.key
  member   = google_service_account.this.member
}

resource "google_secret_manager_secret_iam_member" "this" {
  for_each  = local.secrets
  project   = var.project
  secret_id = each.value
  role      = "roles/secretmanager.secretAccessor"
  member    = google_service_account.this.member
}

resource "random_password" "database" {
  length  = 32
  special = false
}

resource "random_password" "admin" {
  length  = 40
  special = false
}

resource "google_sql_database_instance" "this" {
  project             = var.project
  name                = var.name
  region              = var.region
  database_version    = "POSTGRES_17"
  deletion_protection = var.deletion_protection

  settings {
    edition           = "ENTERPRISE"
    tier              = var.database_tier
    availability_type = var.database_highly_available ? "REGIONAL" : "ZONAL"

    # Only Cloud SQL's own connector reaches it, with IAM. No network is let in.
    ip_configuration {
      ipv4_enabled = true
      ssl_mode     = "ENCRYPTED_ONLY"
    }
    backup_configuration {
      enabled                        = true
      point_in_time_recovery_enabled = true
    }
  }
  depends_on = [google_project_service.needed]
}

resource "google_sql_database" "this" {
  project  = var.project
  name     = "relayorb"
  instance = google_sql_database_instance.this.name
}

resource "google_sql_user" "this" {
  project  = var.project
  name     = "relayorb"
  instance = google_sql_database_instance.this.name
  password = random_password.database.result
}

resource "google_secret_manager_secret" "database" {
  project   = var.project
  secret_id = "${var.name}-database"
  replication {
    auto {}
  }
  depends_on = [google_project_service.needed]
}

resource "google_secret_manager_secret_version" "database" {
  secret      = google_secret_manager_secret.database.id
  secret_data = local.database_url
}

resource "google_secret_manager_secret" "admin" {
  project   = var.project
  secret_id = "${var.name}-admin-key"
  replication {
    auto {}
  }
  depends_on = [google_project_service.needed]
}

resource "google_secret_manager_secret_version" "admin" {
  secret      = google_secret_manager_secret.admin.id
  secret_data = "sk-relayorb-${random_password.admin.result}"
}

# The config holds no keys, but Cloud Run can only mount secrets as files.
resource "google_secret_manager_secret" "config" {
  project   = var.project
  secret_id = "${var.name}-config"
  replication {
    auto {}
  }
  depends_on = [google_project_service.needed]
}

resource "google_secret_manager_secret_version" "config" {
  secret      = google_secret_manager_secret.config.id
  secret_data = jsonencode(local.config)
}

resource "google_secret_manager_secret_iam_member" "config" {
  project   = var.project
  secret_id = google_secret_manager_secret.config.secret_id
  role      = "roles/secretmanager.secretAccessor"
  member    = google_service_account.this.member
}

resource "google_cloud_run_v2_service" "this" {
  project             = var.project
  name                = var.name
  location            = var.region
  ingress             = var.ingress
  deletion_protection = var.deletion_protection
  # The gateway checks keys itself, so clients need no Google account.
  invoker_iam_disabled = true

  template {
    service_account = google_service_account.this.email
    # A long answer may take this long.
    timeout                          = "3600s"
    max_instance_request_concurrency = 500

    scaling {
      min_instance_count = var.instances.min
      max_instance_count = var.instances.max
    }

    containers {
      image = var.image
      args  = ["gateway", "serve", "--config", "/config/relayorb.json", "--listen", "0.0.0.0:8787", "--allow-remote"]
      ports {
        container_port = 8787
      }
      resources {
        limits = { cpu = var.cpu, memory = var.memory }
        # Logs, health checks and batches go on between requests.
        cpu_idle = false
      }
      dynamic "env" {
        for_each = local.secrets
        content {
          name = env.key
          value_source {
            secret_key_ref {
              secret  = env.value
              version = "latest"
            }
          }
        }
      }
      startup_probe {
        period_seconds    = 2
        failure_threshold = 30
        http_get {
          path = "/health/ready"
        }
      }
      liveness_probe {
        period_seconds = 10
        http_get {
          path = "/health/live"
        }
      }
      volume_mounts {
        name       = "config"
        mount_path = "/config"
      }
      volume_mounts {
        name       = "cloudsql"
        mount_path = "/cloudsql"
      }
    }

    volumes {
      name = "config"
      secret {
        secret = google_secret_manager_secret.config.secret_id
        items {
          # The number and not "latest", so that a changed config starts the gateways again.
          version = google_secret_manager_secret_version.config.version
          path    = "relayorb.json"
        }
      }
    }
    volumes {
      name = "cloudsql"
      cloud_sql_instance {
        instances = [google_sql_database_instance.this.connection_name]
      }
    }
  }

  depends_on = [
    google_project_iam_member.this,
    google_secret_manager_secret_iam_member.config,
    google_secret_manager_secret_iam_member.this,
    google_secret_manager_secret_version.admin,
    google_secret_manager_secret_version.database,
    google_sql_database.this,
    google_sql_user.this,
  ]
}
