using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Mvc;
using System;
using System.Threading.Tasks;
using VendorCoreApi.UseCases.FileStorage;

namespace VendorCoreApi.Controllers;

[ApiController, Route("api/v1/[controller]")]
public class FilesController(FileService fileService) : ControllerBase
{
    private const double DEFAULT_MINUTES_TO_EXPIRE = 120;

    private readonly FileService _fileService = fileService;

    [HttpGet("upload-url")]
    [ProducesResponseType(typeof(FileResponse), 200)]
    public VsApiResult<FileResponse> GetUploadUrl([FromQuery] UploadCommand uploadCommand)
    {
        return _fileService.GeneratePresignedUploadUrlAsync(uploadCommand);
    }

    [HttpGet("download-url")]
    [ProducesResponseType(typeof(FileResponse), 200)]
    public async Task<VsApiResult<FileResponse>> GetDownloadUrl(
        [FromQuery] Guid fileId)
    {
        return await _fileService.GeneratePresignedDownloadUrlAsync(fileId, DEFAULT_MINUTES_TO_EXPIRE);
    }

    [AllowAnonymous]
    [HttpGet("{fileId}/download-url")]
    [ProducesResponseType(302)]
    public async Task<IActionResult> DownloadFile(
        [FromRoute] Guid fileId)
    {
        var file = await _fileService.GeneratePresignedDownloadUrlAsync(fileId, DEFAULT_MINUTES_TO_EXPIRE);

        return Redirect(file.Value.PresignedModel.Url);
    }
}

public class UploadCommand
{
    public string FileName { get; set; }

    public string ContentType { get; set; }
}
