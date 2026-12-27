variable "project" {
  description = "The Google Cloud project."
  type        = string
}

variable "region" {
  description = "Where everything runs, such as europe-west1."
  type        = string
}

variable "name" {
  description = "The name of the service, and the start of the other names."
  type        = string
  default     = "relayorb"

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{4,24}[a-z0-9]$", var.name))
    error_message = "Use 6 to 26 lowercase letters, digits and hyphens."
  }
}

variable "image" {
  description = "RelayOrb's image, best with a version. Cloud Run reads images from Docker Hub and Artifact Registry, so point it at an Artifact Registry repository that mirrors ghcr.io."
  type        = string
}

variable "config" {
  description = "RelayOrb's configuration, see https://relayorb.com/docs/configuration. Keys go into secrets."
  type        = any
}

variable "secrets" {
  description = "Variables and the names of the secrets in Secret Manager that hold them, such as { OPENAI_API_KEY = \"openai-key\" }."
  type        = map(string)
  default     = {}
}

variable "vertex" {
  description = "Whether the gateway may use models on Vertex AI in this project."
  type        = bool
  default     = false
}

variable "ingress" {
  description = "Who can reach it: INGRESS_TRAFFIC_ALL, INGRESS_TRAFFIC_INTERNAL_LOAD_BALANCER or INGRESS_TRAFFIC_INTERNAL_ONLY."
  type        = string
  default     = "INGRESS_TRAFFIC_ALL"
}

variable "instances" {
  description = "The fewest and the most gateways. They share one database, so budgets hold across all."
  type        = object({ min = number, max = number })
  default     = { min = 1, max = 5 }
}

variable "cpu" {
  type    = string
  default = "1"
}

variable "memory" {
  type    = string
  default = "512Mi"
}

variable "database_tier" {
  description = "The size of the Cloud SQL instance."
  type        = string
  default     = "db-custom-1-3840"
}

variable "database_highly_available" {
  description = "Keeps a second database in another zone. No request is served without the database."
  type        = bool
  default     = false
}

variable "deletion_protection" {
  description = "Refuses to delete the service and the database."
  type        = bool
  default     = true
}
