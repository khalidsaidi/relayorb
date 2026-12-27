output "url" {
  description = "Clients use this address with /v1, and the dashboard is at /admin."
  value       = google_cloud_run_v2_service.this.uri
}

output "admin_key_secret" {
  description = "The secret with the key for the dashboard."
  value       = google_secret_manager_secret.admin.secret_id
}
