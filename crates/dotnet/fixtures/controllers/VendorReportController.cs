using GridSystems.Delorean.VendorBR.BRs;
using GridSystems.Delorean.VendorBR.Models;
using GridSystems.Ecosystem.ExportToExcel;
using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Mvc;
using Microsoft.AspNetCore.Routing;

namespace VendorCoreApi.Controllers;

[Route("api/[controller]")]
[ApiController]
[ExcludeFromDescription]
[ApiExplorerSettings(IgnoreApi = true)]
[Obsolete("Use an api/v1 endpoint instead. If it doesn't exist contact the VendorNetwork team to implement.")]
public class VendorReportController(VendorReportBR vendorReportBR) : ControllerBase
{
    private readonly VendorReportBR _vendorReportBR = vendorReportBR;

    // GET: api/VendorReport
    [HttpGet]
    [Authorize]
    public async Task<IActionResult> Get([FromQuery] QueryVendorReportModel query)
    {
        return Ok(await _vendorReportBR.GetStatusReport(query));
    }


    // GET: api/VendorReport/Export
    [Route("Export")]
    [HttpPost()]
    [Authorize]
    public async Task<IActionResult> Export([FromQuery] QueryVendorReportModel query)
    {
        var reportName = "VendorStatusReport.xlsx";
        var excelData = await _vendorReportBR.GetVendorStatusReportForExport(query);
        var stream = ExcelHelper.GenerateFileForDownload(reportName, string.Empty, "A1", excelData);
        if (stream == null)
        {
            return NotFound();
        }
        return File(stream, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", reportName);
    }
}
