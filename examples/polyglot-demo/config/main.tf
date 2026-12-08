resource "aws_s3_bucket" "site" {
  bucket = "my-site-bucket"
  tags = {
    Env = "prod"
  }
}
